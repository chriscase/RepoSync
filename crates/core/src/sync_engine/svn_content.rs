//! Carrying one SVN revision's file content into the Git checkout as exact bytes.
//!
//! A text patch cannot express binary files, empty files, bytes that are not UTF-8 or
//! carriage returns. Each path a revision changed is therefore exported from SVN at that
//! revision and written whole. Git never receives content that passed through a `String`.
//!
//! The steps are separate so that a failure leaves nothing half done:
//!
//! 1. [`fetch_revision_content`] exports into a temporary directory outside the checkout.
//!    A network or SVN failure here has not touched Git.
//! 2. [`write_revision_content`] writes into the checkout and reports what it created, so
//!    that the caller can undo a failure.
//! 3. [`verify_revision_commit`] reads the new commit and the checkout back before the push.
//!
//! File type and the executable bit are not carried here. An SVN link is written as the
//! regular file SVN stores for it, and files are written without the executable bit.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::errors::SvnError;
use crate::svn::client::{SvnClient, SvnRevisionEntry};

/// Above this many changed files, one export of their common directory replaces one
/// export per file.
const PER_FILE_EXPORT_LIMIT: usize = 16;

/// The content of one SVN revision, held outside the Git checkout.
pub(super) struct RevisionContent {
    /// Keeps the exported files alive until verification has read them.
    _export: tempfile::TempDir,
    /// Branch-relative path and the exported node holding its content.
    files: Vec<(String, PathBuf)>,
    /// Files the revision deleted.
    deleted_files: Vec<String>,
    /// Directories the revision deleted, deepest first.
    deleted_dirs: Vec<String>,
}

impl RevisionContent {
    /// The files this revision adds or changes.
    pub(super) fn written_paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(path, _)| path.as_str())
    }
}

/// What [`write_revision_content`] created, so that a failed revision can be undone.
#[derive(Default)]
pub(super) struct WrittenPaths {
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

impl WrittenPaths {
    /// Remove the files and directories this revision created. Tracked files it changed
    /// or deleted are restored by the caller's reset to the previous commit.
    pub(super) fn remove_created(&self) {
        for file in &self.created_files {
            let _ = std::fs::remove_file(file);
        }
        for dir in self.created_dirs.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn io_error(detail: String) -> std::io::Error {
    std::io::Error::other(detail)
}

/// The deepest directory that contains every path, or the root.
fn common_directory(paths: &[&str]) -> String {
    let mut common: Option<Vec<&str>> = None;
    for path in paths {
        let mut parent: Vec<&str> = path.split('/').collect();
        parent.pop();
        common = Some(match common {
            None => parent,
            Some(current) => current
                .iter()
                .zip(parent.iter())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| *a)
                .collect(),
        });
    }
    common.unwrap_or_default().join("/")
}

/// Export every file the revision added or changed, skipping `exclude`.
pub(super) async fn fetch_revision_content(
    svn: &SvnClient,
    revision: i64,
    entries: &[SvnRevisionEntry],
    exclude: &[String],
) -> Result<RevisionContent, SvnError> {
    let wanted = |entry: &&SvnRevisionEntry| !exclude.contains(&entry.path);
    let deleted_files: Vec<String> = entries
        .iter()
        .filter(wanted)
        .filter(|entry| entry.deleted && !entry.is_dir)
        .map(|entry| entry.path.clone())
        .collect();
    let mut deleted_dirs: Vec<String> = entries
        .iter()
        .filter(|entry| entry.deleted && entry.is_dir)
        .map(|entry| entry.path.clone())
        .collect();
    deleted_dirs.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let present: Vec<&str> = entries
        .iter()
        .filter(wanted)
        .filter(|entry| !entry.deleted && !entry.is_dir)
        .map(|entry| entry.path.as_str())
        .collect();

    let export = tempfile::tempdir().map_err(SvnError::IoError)?;
    let mut files = Vec::with_capacity(present.len());
    if present.len() <= PER_FILE_EXPORT_LIMIT {
        for (index, path) in present.iter().enumerate() {
            let node = export.path().join(format!("f{index}"));
            svn.export_exact(path, revision, &node).await?;
            files.push(((*path).to_string(), node));
        }
    } else {
        let directory = common_directory(&present);
        let root = export.path().join("tree");
        svn.export_exact(&directory, revision, &root).await?;
        for path in present {
            let below = if directory.is_empty() {
                path
            } else {
                &path[directory.len() + 1..]
            };
            files.push((path.to_string(), root.join(below)));
        }
    }
    for (path, node) in &files {
        // An export that did not produce a changed file would otherwise be
        // discovered only as a missing file in the commit.
        std::fs::symlink_metadata(node).map_err(|error| SvnError::WorkingCopyError {
            path: path.clone(),
            detail: format!("SVN export of r{revision} did not produce this file: {error}"),
        })?;
    }
    Ok(RevisionContent {
        _export: export,
        files,
        deleted_files,
        deleted_dirs,
    })
}

/// The bytes SVN stores for an exported node. A link is the text `link <target>`.
enum ExportedNode {
    File(std::fs::File),
    Link(Vec<u8>),
}

fn open_exported(node: &Path) -> std::io::Result<ExportedNode> {
    let meta = std::fs::symlink_metadata(node)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(node)?;
        let mut bytes = b"link ".to_vec();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            bytes.extend_from_slice(target.as_os_str().as_bytes());
        }
        #[cfg(not(unix))]
        bytes.extend_from_slice(target.to_string_lossy().as_bytes());
        return Ok(ExportedNode::Link(bytes));
    }
    if !meta.is_file() {
        return Err(io_error(format!(
            "exported node '{}' is not a file",
            node.display()
        )));
    }
    Ok(ExportedNode::File(std::fs::File::open(node)?))
}

/// Put the exported bytes at `target` in one step: a complete file under Git's own
/// directory is renamed into place, so an interrupted run leaves the old file or the
/// new one and never part of a file.
fn place_exported(
    node: &Path,
    staging: &Path,
    target: &Path,
    existing: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    let mut out = std::fs::File::create(staging)?;
    match open_exported(node)? {
        ExportedNode::File(mut source) => {
            std::io::copy(&mut source, &mut out)?;
        }
        ExportedNode::Link(bytes) => std::io::Write::write_all(&mut out, &bytes)?,
    }
    match existing {
        // A file that is already there keeps its mode.
        Some(permissions) => out.set_permissions(permissions)?,
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                out.set_permissions(std::fs::Permissions::from_mode(0o644))?;
            }
        }
    }
    out.sync_all()?;
    drop(out);
    std::fs::rename(staging, target)
}

fn same_bytes(node: &Path, target: &Path) -> std::io::Result<bool> {
    let mut written = std::fs::File::open(target)?;
    match open_exported(node)? {
        ExportedNode::Link(bytes) => {
            let mut actual = Vec::new();
            written.read_to_end(&mut actual)?;
            Ok(actual == bytes)
        }
        ExportedNode::File(mut source) => {
            if source.metadata()?.len() != written.metadata()?.len() {
                return Ok(false);
            }
            let (mut a, mut b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
            loop {
                let read = source.read(&mut a)?;
                if read == 0 {
                    return Ok(true);
                }
                written.read_exact(&mut b[..read])?;
                if a[..read] != b[..read] {
                    return Ok(false);
                }
            }
        }
    }
}

fn tracked(index: &git2::Index, path: &str) -> bool {
    index.get_path(Path::new(path), 0).is_some()
}

/// Write the revision into the checkout at `repo_path`.
///
/// Nothing is written through a link. A file Git does not track is never removed, and it
/// is left in place only when it already holds SVN's bytes, which is what an interrupted
/// earlier run of this revision leaves behind. On an error the checkout may hold part of
/// the revision: the caller undoes it with `created` and a reset to the previous commit.
pub(super) fn write_revision_content(
    repo_path: &Path,
    content: &RevisionContent,
    created: &mut WrittenPaths,
) -> std::io::Result<()> {
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| io_error(format!("cannot open the Git checkout: {error}")))?;
    let index = repo
        .index()
        .map_err(|error| io_error(format!("cannot read the Git index: {error}")))?;
    let staging = repo.path().join("reposync-svn-content.tmp");
    let validate = |path: &str| {
        crate::svn::operand::validate_relative_path(path)
            .map_err(|error| io_error(format!("SVN path '{path}' cannot be written: {error}")))
    };

    // Deletions first, so that a path that changes between a file and a
    // directory in one revision is free before its replacement is written.
    for path in &content.deleted_files {
        validate(path)?;
        let mut current = repo_path.to_path_buf();
        let components: Vec<&str> = path.split('/').collect();
        for (position, component) in components.iter().enumerate() {
            current.push(component);
            let last = position + 1 == components.len();
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if last => {
                    // Only what Git tracks is this revision's to remove.
                    if !meta.is_dir() && tracked(&index, path) {
                        std::fs::remove_file(&current)?;
                    }
                }
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => break, // Not a directory: nothing of ours is below it.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            }
        }
    }
    for dir in &content.deleted_dirs {
        validate(dir)?;
        let target = repo_path.join(dir);
        if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_dir()) {
            // Files Git holds that SVN never had keep their directory.
            let _ = std::fs::remove_dir(&target);
        }
    }

    for (path, node) in &content.files {
        validate(path)?;
        let mut current = repo_path.to_path_buf();
        let components: Vec<&str> = path.split('/').collect();
        let mut existing = None;
        let mut already_there = false;
        for (position, component) in components.iter().enumerate() {
            current.push(component);
            let last = position + 1 == components.len();
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if last && meta.is_file() => {
                    if tracked(&index, path) {
                        existing = Some(meta.permissions());
                    } else if same_bytes(node, &current)? {
                        already_there = true;
                    } else {
                        return Err(io_error(format!(
                            "'{path}' exists in the Git checkout with other content and is not tracked; it is not replaced"
                        )));
                    }
                }
                Ok(meta) if !last && meta.is_dir() => {}
                Ok(_) => {
                    return Err(io_error(format!(
                        "'{path}' cannot be written: '{}' is not a regular {}",
                        current.display(),
                        if last { "file" } else { "directory" }
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if last {
                        created.created_files.push(current.clone());
                    } else {
                        std::fs::create_dir(&current)?;
                        created.created_dirs.push(current.clone());
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if !already_there {
            place_exported(node, &staging, &current, existing)?;
        }
    }
    Ok(())
}

fn git_output(repo_path: &Path, args: &[&str], stdin: Option<&[u8]>) -> std::io::Result<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .current_dir(repo_path)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    if let Some(bytes) = stdin {
        use std::io::Write;
        // The child reads all of stdin before it writes anything of size.
        child
            .stdin
            .take()
            .ok_or_else(|| io_error("git stdin unavailable".into()))?
            .write_all(bytes)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io_error(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// Stage the written files by their literal names, including a name an ignore rule
/// covers: SVN holds the file, so Git must too.
pub(super) fn stage_written_paths(
    repo_path: &Path,
    content: &RevisionContent,
) -> std::io::Result<()> {
    if content.files.is_empty() {
        return Ok(());
    }
    let mut list = Vec::new();
    for (path, _) in &content.files {
        list.extend_from_slice(path.as_bytes());
        list.push(0);
    }
    git_output(
        repo_path,
        &[
            "--literal-pathspecs",
            "add",
            "--force",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ],
        Some(&list),
    )?;
    Ok(())
}

/// Whether the checkout differs from its commit, once the written files are staged.
pub(super) fn checkout_differs(repo_path: &Path) -> std::io::Result<bool> {
    Ok(!git_output(
        repo_path,
        &["status", "--porcelain", "--untracked-files=all"],
        None,
    )?
    .is_empty())
}

/// Whether `blob` is the Git LFS pointer for exactly the exported bytes.
fn is_lfs_pointer_for(blob: &[u8], node: &Path) -> std::io::Result<bool> {
    use sha2::Digest;
    const HEADER: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
    if blob.len() > 1024 || !blob.starts_with(HEADER) {
        return Ok(false);
    }
    let mut hasher = sha2::Sha256::new();
    let mut size = 0u64;
    match open_exported(node)? {
        ExportedNode::Link(bytes) => {
            size = bytes.len() as u64;
            hasher.update(&bytes);
        }
        ExportedNode::File(mut source) => {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = source.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                size += read as u64;
                hasher.update(&buffer[..read]);
            }
        }
    }
    let expected = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n",
        hex::encode(hasher.finalize())
    );
    Ok(blob == expected.as_bytes())
}

fn blob_holds(blob: &[u8], node: &Path) -> std::io::Result<bool> {
    let same = match open_exported(node)? {
        ExportedNode::Link(bytes) => blob == bytes.as_slice(),
        ExportedNode::File(mut source) => {
            if source.metadata()?.len() != blob.len() as u64 {
                false
            } else {
                let mut expected = Vec::with_capacity(blob.len());
                source.read_to_end(&mut expected)?;
                expected == blob
            }
        }
    };
    Ok(same || is_lfs_pointer_for(blob, node)?)
}

/// Read `commit` and the checkout back against the exported SVN content.
///
/// Returns the first difference in words. `Ok(())` means every changed file is in the
/// commit as a regular file holding SVN's bytes (or the Git LFS pointer for them), every
/// deleted file is absent from it, the checkout holds SVN's bytes, and Git reports the
/// checkout equal to the commit. A Git attribute that rewrites content on commit, such
/// as line-ending conversion, is reported here and not published.
pub(super) fn verify_revision_commit(
    repo_path: &Path,
    commit: &str,
    content: &RevisionContent,
) -> Result<(), String> {
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| format!("cannot open the Git checkout: {error}"))?;
    let tree = git2::Oid::from_str(commit)
        .and_then(|oid| repo.find_commit(oid))
        .and_then(|commit| commit.tree())
        .map_err(|error| format!("cannot read the new commit: {error}"))?;
    let written: BTreeSet<&str> = content
        .files
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    for (path, node) in &content.files {
        let Ok(entry) = tree.get_path(Path::new(path)) else {
            return Err(format!("'{path}' is missing from the Git commit"));
        };
        if entry.filemode() != 0o100644 {
            return Err(format!(
                "'{path}' is in the Git commit with mode {:o}, not as a regular file",
                entry.filemode()
            ));
        }
        let blob = repo
            .find_blob(entry.id())
            .map_err(|error| format!("'{path}' could not be read from the Git commit: {error}"))?;
        match blob_holds(blob.content(), node) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "'{path}' in the Git commit does not hold the bytes SVN stores"
                ));
            }
            Err(error) => return Err(format!("'{path}' could not be compared: {error}")),
        }
        match same_bytes(node, &repo_path.join(path)) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "'{path}' in the Git checkout does not hold the bytes SVN stores"
                ));
            }
            Err(error) => return Err(format!("'{path}' could not be read back: {error}")),
        }
    }
    for path in &content.deleted_files {
        if written.contains(path.as_str()) {
            continue;
        }
        // A file replaced by a directory of the same name is gone as a file.
        if tree
            .get_path(Path::new(path))
            .is_ok_and(|entry| entry.kind() != Some(git2::ObjectType::Tree))
        {
            return Err(format!(
                "'{path}' was deleted in SVN and is still in the Git commit"
            ));
        }
    }
    let status = git_output(
        repo_path,
        &["status", "--porcelain", "--untracked-files=no"],
        None,
    )
    .map_err(|error| format!("cannot compare the checkout with the new commit: {error}"))?;
    if !status.is_empty() {
        return Err(format!(
            "the Git checkout differs from the new commit: {}",
            String::from_utf8_lossy(&status)
                .lines()
                .next()
                .unwrap_or_default()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_directory_is_the_deepest_shared_parent() {
        assert_eq!(common_directory(&["a/b/c.txt", "a/b/d.txt"]), "a/b");
        assert_eq!(common_directory(&["a/b/c.txt", "a/x.txt"]), "a");
        assert_eq!(common_directory(&["a/b.txt", "ab/c.txt"]), "");
        assert_eq!(common_directory(&["top.txt", "a/b.txt"]), "");
        assert_eq!(common_directory(&["only/one.txt"]), "only");
    }
}
