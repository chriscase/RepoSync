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
//! The executable bit follows `svn:executable`, and an SVN link (`svn:special`) is a
//! Git link with the same target. A link's target is data: it is never resolved, and
//! nothing is read or written through a link.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::errors::SvnError;
use crate::svn::client::{SvnClient, SvnRevisionEntry};

/// How many files of one revision are exported from SVN at the same time.
const CONCURRENT_EXPORTS: usize = 8;

/// The one path whose Git content is not SVN's bytes alone: the engine adds its Git
/// LFS tracking lines to the attributes file at the root of the checkout.
pub(super) const ROOT_ATTRIBUTES: &str = ".gitattributes";

/// The content of one SVN revision, held outside the Git checkout.
pub(super) struct RevisionContent {
    /// Keeps the exported files alive until verification has read them.
    _export: tempfile::TempDir,
    /// Branch-relative path and the exported node holding its content.
    files: Vec<(String, PathBuf)>,
    /// The written files SVN marks executable (`svn:executable`).
    executable: BTreeSet<String>,
    /// The written files whose mode this revision decides: it added the file or
    /// changed its properties. Any other file keeps the mode Git has for it.
    mode_from_svn: BTreeSet<String>,
    /// Files the revision deleted.
    deleted_files: Vec<String>,
    /// Directories the revision deleted, deepest first.
    deleted_dirs: Vec<String>,
}

impl RevisionContent {
    /// Whether SVN added, changed or deleted the root attributes file in this revision.
    pub(super) fn touches_root_attributes(&self) -> bool {
        self.files.iter().any(|(path, _)| path == ROOT_ATTRIBUTES)
            || self
                .deleted_files
                .iter()
                .any(|path| path == ROOT_ATTRIBUTES)
    }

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
    // One export per changed file, so nothing the revision did not change is ever
    // fetched, several at a time so that a wide revision stays quick.
    for (index, path) in present.iter().enumerate() {
        files.push((path.to_string(), export.path().join(format!("f{index}"))));
    }
    for batch in files.chunks(CONCURRENT_EXPORTS) {
        let mut exports = tokio::task::JoinSet::new();
        for (path, node) in batch {
            let (svn, path, node) = (svn.clone(), path.clone(), node.clone());
            exports.spawn(async move { svn.export_exact(&path, revision, &node).await });
        }
        while let Some(finished) = exports.join_next().await {
            finished.map_err(|error| SvnError::IoError(std::io::Error::other(error)))??;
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
    let mut executable = BTreeSet::new();
    for (path, node) in &files {
        if exported_as_executable(node).map_err(SvnError::IoError)? {
            executable.insert(path.clone());
        }
    }
    let mode_from_svn = entries
        .iter()
        .filter(|entry| !entry.is_dir && (entry.added || entry.props_modified))
        .map(|entry| entry.path.clone())
        .collect();
    Ok(RevisionContent {
        _export: export,
        files,
        executable,
        mode_from_svn,
        deleted_files,
        deleted_dirs,
    })
}

/// The directories on which `revision` set `svn:externals` and that declare one at
/// that revision, relative to the client URL (`""` is the URL itself).
///
/// A directory the revision added declares one newly, however it got there: it is
/// read with everything below it, in one request. So is a path in `new_nodes`, the
/// paths the SVN log says the revision added or replaced, that the content
/// difference does not show as added: a directory put in the place of another one.
/// A directory whose properties the revision changed is counted only when its
/// `svn:externals` value is not the one it held in the revision before: a change
/// to another property of a directory that already carried an external sets
/// nothing.
pub(super) async fn externals_set_by_revision(
    svn: &SvnClient,
    revision: i64,
    changes: &crate::svn::client::SvnRevisionChanges,
    new_nodes: &BTreeSet<&str>,
) -> Result<Vec<String>, SvnError> {
    let mut declared = BTreeSet::new();
    let mut added: Vec<&str> = changes
        .entries
        .iter()
        .filter(|entry| entry.is_dir && entry.added && !entry.deleted)
        .map(|entry| entry.path.as_str())
        .collect();
    // A replaced directory shows in the content difference as changed, or not at
    // all when the new one holds what the old one held.
    added.extend(new_nodes.iter().copied().filter(|path| {
        !path.is_empty()
            && !changes
                .entries
                .iter()
                .any(|entry| entry.path == *path && (!entry.is_dir || entry.added || entry.deleted))
    }));
    added.sort_unstable();
    added.dedup();
    let mut topmost: Vec<&str> = Vec::new();
    for dir in added {
        let below = |top: &&str| {
            dir.strip_prefix(*top)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        if !topmost.iter().any(below) {
            topmost.push(dir);
        }
    }
    for dir in &topmost {
        declared.extend(svn.externals_declared(dir, Some(revision), true).await?);
    }
    let mut props_modified: Vec<&str> = changes
        .entries
        .iter()
        .filter(|entry| entry.is_dir && entry.props_modified && !entry.added && !entry.deleted)
        .map(|entry| entry.path.as_str())
        .collect();
    if changes.root_props_modified {
        props_modified.push("");
    }
    for dir in props_modified {
        let Some(now) = svn.externals_value(dir, revision).await? else {
            continue;
        };
        if svn.externals_value(dir, revision - 1).await? != Some(now) {
            declared.insert(dir.to_string());
        }
    }
    Ok(declared.into_iter().collect())
}

/// Whether SVN marks the exported file executable. An export sets the file's mode
/// from `svn:executable`. A link has no such bit of its own.
fn exported_as_executable(node: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(node)?;
        Ok(meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = node;
        Ok(false)
    }
}

/// What SVN stores for an exported node: a file's bytes, or a link's target.
enum ExportedNode {
    File(std::fs::File),
    Link(Vec<u8>),
}

fn open_exported(node: &Path) -> std::io::Result<ExportedNode> {
    let meta = std::fs::symlink_metadata(node)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(node)?;
        let mut bytes = Vec::new();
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

/// The target of the link at `path`, or `None` when it is not a link.
fn link_target(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if !std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok(None);
    }
    let target = std::fs::read_link(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Some(target.as_os_str().as_bytes().to_vec()))
    }
    #[cfg(not(unix))]
    Ok(Some(target.to_string_lossy().into_owned().into_bytes()))
}

/// Put the exported node at `target` in one step: a complete file or link under Git's
/// own directory is renamed into place, so an interrupted run leaves the old node or
/// the new one and never part of a file. A link is recreated with the same target,
/// which is not resolved.
fn place_exported(
    node: &Path,
    staging: &Path,
    target: &Path,
    executable: bool,
) -> std::io::Result<()> {
    match std::fs::remove_file(staging) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match open_exported(node)? {
        ExportedNode::File(mut source) => {
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(staging)?;
            std::io::copy(&mut source, &mut out)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if executable { 0o755 } else { 0o644 };
                out.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = executable;
            out.sync_all()?;
        }
        ExportedNode::Link(link) => {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&link), staging)?;
            }
            #[cfg(not(unix))]
            {
                let _ = link;
                return Err(io_error(
                    "an SVN link cannot be carried to Git on this platform".into(),
                ));
            }
        }
    }
    std::fs::rename(staging, target)
}

/// Whether `target` holds what the exported node holds, as the same type: a link with
/// the same target, or a file with the same bytes. Neither side is read through a link.
fn same_bytes(node: &Path, target: &Path) -> std::io::Result<bool> {
    let existing_link = link_target(target)?;
    match open_exported(node)? {
        ExportedNode::Link(link) => Ok(existing_link.is_some_and(|actual| actual == link)),
        ExportedNode::File(mut source) => {
            if existing_link.is_some() || !std::fs::symlink_metadata(target)?.is_file() {
                return Ok(false);
            }
            let mut written = std::fs::File::open(target)?;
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

fn is_link(node: &Path) -> std::io::Result<bool> {
    Ok(std::fs::symlink_metadata(node)?.file_type().is_symlink())
}

fn unix_mode_matches(meta: &std::fs::Metadata, executable: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111 != 0) == executable
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, executable);
        true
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
    for (path, node) in &content.files {
        if !is_link(node)? {
            continue;
        }
        // Git stores a link as a link only where the checkout can hold one.
        if repo
            .config()
            .and_then(|config| config.get_bool("core.symlinks"))
            .is_ok_and(|enabled| !enabled)
        {
            return Err(io_error(format!(
                "'{path}' is a link in SVN and this Git checkout cannot hold links (core.symlinks is false)"
            )));
        }
        if crate::import_links::is_git_control_name(path) {
            return Err(io_error(format!(
                "'{path}' is a link in SVN; Git reads a file of that name for its own rules and it is not carried as a link"
            )));
        }
    }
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
        let mut executable = content.executable.contains(path);
        let mut current = repo_path.to_path_buf();
        let components: Vec<&str> = path.split('/').collect();
        let mut already_there = false;
        for (position, component) in components.iter().enumerate() {
            current.push(component);
            let last = position + 1 == components.len();
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if last && (meta.is_file() || meta.file_type().is_symlink()) => {
                    if tracked(&index, path) {
                        // Replaced below with SVN's node, whether it was a file or
                        // a link. The executable bit is SVN's when this revision
                        // decides it, and otherwise stays as Git has it: an edit
                        // of content is not a mode change.
                        if meta.is_file() && !content.mode_from_svn.contains(path) {
                            executable = unix_mode_matches(&meta, true);
                        }
                    } else if same_bytes(node, &current)?
                        && (meta.file_type().is_symlink() || unix_mode_matches(&meta, executable))
                    {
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
            place_exported(node, &staging, &current, executable)?;
        }
    }
    Ok(())
}

/// `git` in the pair's checkout for staging and comparing. These commands run
/// the Git LFS clean filter, so they carry
/// [`crate::lfs::NO_HOOKS_GIT_OPTIONS`]: Git LFS would otherwise write its
/// hooks, into a shared hooks directory when one is configured.
fn git_output(repo_path: &Path, args: &[&str], stdin: Option<&[u8]>) -> std::io::Result<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .current_dir(repo_path)
        .args(crate::lfs::NO_HOOKS_GIT_OPTIONS)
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
pub(crate) fn is_lfs_pointer_for(blob: &[u8], node: &Path) -> std::io::Result<bool> {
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

/// Why a local commit's Git LFS content cannot be published.
pub(super) enum LfsCommitRefusal {
    /// A file under a Git LFS rule is in the commit as something other than
    /// the pointer for its content: the checkout's LFS filter is not Git LFS's.
    NotPointer(String),
    /// SVN itself holds Git LFS pointer text at a path under a Git LFS rule.
    /// The clean filter leaves such text as it is.
    SvnHoldsPointerText(String),
}

/// The Git LFS objects the local commit `commit` needs on the remote.
///
/// Two things are checked. With `content` (an SVN revision's files), each of
/// `lfs_paths`, the written files Git's attributes give to Git LFS, must be in
/// the commit as the pointer for exactly the bytes SVN stores. And every regular
/// file the commit changes on a path under a Git LFS rule, whoever wrote it (an
/// SVN revision, decided conflict content, or `git add` converting a file Git
/// still stored whole), must be a complete pointer, or empty, which Git LFS
/// stores as it is. Each pointer's object must be in the checkout's local LFS
/// store at the pointer's size.
pub(super) fn committed_lfs_objects(
    repo_path: &Path,
    commit: &str,
    content: Option<&RevisionContent>,
    lfs_paths: &[String],
) -> Result<Vec<String>, LfsCommitRefusal> {
    let broken = LfsCommitRefusal::NotPointer;
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| broken(format!("cannot open the Git checkout: {error}")))?;
    let tree = git2::Oid::from_str(commit)
        .and_then(|oid| repo.find_commit(oid))
        .and_then(|commit| commit.tree())
        .map_err(|error| broken(format!("cannot read Git commit {commit}: {error}")))?;
    let local_object = |path: &str, pointer: &crate::lfs::LfsPointer| {
        let object = crate::lfs::local_lfs_object_path(repo_path, &pointer.oid);
        if std::fs::metadata(&object).is_ok_and(|meta| meta.is_file() && meta.len() == pointer.size)
        {
            Ok(())
        } else {
            Err(broken(format!(
                "the Git LFS object {} for '{path}' is not in the checkout's local store",
                pointer.oid
            )))
        }
    };
    let mut oids = BTreeSet::new();
    for path in lfs_paths {
        let Some((_, node)) =
            content.and_then(|content| content.files.iter().find(|(written, _)| written == path))
        else {
            return Err(broken(format!(
                "'{path}' is not a file this revision wrote"
            )));
        };
        let blob = tree
            .get_path(Path::new(path))
            .and_then(|entry| repo.find_blob(entry.id()))
            .map_err(|error| {
                broken(format!(
                    "'{path}' could not be read from the Git commit: {error}"
                ))
            })?;
        let compared =
            |error: std::io::Error| broken(format!("'{path}' could not be compared: {error}"));
        let is_pointer = is_lfs_pointer_for(blob.content(), node).map_err(compared)?;
        let pointer = crate::lfs::canonical_lfs_pointer(blob.content()).filter(|_| is_pointer);
        let Some(pointer) = pointer else {
            // The clean filter leaves text it reads as a pointer as it is: the
            // commit then holds SVN's own bytes, and they are pointer text.
            let unchanged_pointer_text = !blob.content().is_empty()
                && crate::lfs::may_be_lfs_pointer(blob.content())
                && match open_exported(node).map_err(compared)? {
                    ExportedNode::Link(_) => false,
                    ExportedNode::File(mut source) => {
                        let mut bytes = Vec::new();
                        source
                            .by_ref()
                            .take(blob.content().len() as u64 + 1)
                            .read_to_end(&mut bytes)
                            .map_err(compared)?;
                        bytes == blob.content()
                    }
                }
                && (crate::lfs::begins_like_lfs_pointer(blob.content())
                    || crate::lfs::git_lfs_reads_as_pointer(repo_path, blob.content(), None)
                        .unwrap_or(false));
            if unchanged_pointer_text {
                return Err(LfsCommitRefusal::SvnHoldsPointerText(format!(
                    "'{path}' holds Git LFS pointer text in SVN itself ({} bytes), and a rule in Git's .gitattributes gives that path to Git LFS",
                    blob.content().len()
                )));
            }
            return Err(broken(format!(
                "'{path}' has the Git LFS attribute and was committed as a file of {} bytes that is not the Git LFS pointer for SVN's content",
                blob.content().len()
            )));
        };
        local_object(path, &pointer)?;
        oids.insert(pointer.oid);
    }
    // Everything else the commit changed: decided conflict content, and files
    // that an LFS rule covers and that Git still stored whole, which `git add`
    // converts. Their objects go to the remote with the others.
    let parent_tree = git2::Oid::from_str(commit)
        .and_then(|oid| repo.find_commit(oid))
        .and_then(|commit| commit.parent(0))
        .and_then(|parent| parent.tree())
        .ok();
    let diff = repo
        .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
        .map_err(|error| {
            broken(format!(
                "cannot compare Git commit {commit} with its parent: {error}"
            ))
        })?;
    let mut others: Vec<(String, Vec<u8>)> = Vec::new();
    for delta in diff.deltas() {
        let file = delta.new_file();
        let Some(path) = file.path().and_then(Path::to_str) else {
            continue;
        };
        if file.id().is_zero()
            || !matches!(
                file.mode(),
                git2::FileMode::Blob | git2::FileMode::BlobExecutable
            )
            || lfs_paths.iter().any(|known| known == path)
        {
            continue;
        }
        let Ok(blob) = repo.find_blob(file.id()) else {
            continue;
        };
        if !blob.content().is_empty() {
            others.push((path.to_string(), blob.content().to_vec()));
        }
    }
    if !others.is_empty() {
        let paths: Vec<String> = others.iter().map(|(path, _)| path.clone()).collect();
        let filters = crate::lfs::checkout_filter_attributes(repo_path, &paths).map_err(broken)?;
        for (path, blob) in others {
            if filters.get(&path).map(String::as_str) != Some("lfs") {
                // No LFS rule: a file that holds pointer text is literal text.
                continue;
            }
            let Some(pointer) = crate::lfs::canonical_lfs_pointer(&blob) else {
                return Err(broken(format!(
                    "'{path}' has the Git LFS attribute and was committed as a file of {} bytes that is not a Git LFS pointer",
                    blob.len()
                )));
            };
            local_object(&path, &pointer)?;
            oids.insert(pointer.oid);
        }
    }
    Ok(oids.into_iter().collect())
}

/// The first way in which `commit` does not hold the revision's content, in words.
///
/// `None` means every changed file is in the commit as a regular file whose stored bytes
/// are SVN's (or the Git LFS pointer for them) and whose executable bit is SVN's
/// `svn:executable`, every changed link is in the commit as a link with SVN's target,
/// and every deleted file or link is absent from it.
/// The stored bytes are compared, not the checkout: a Git attribute that rewrites content
/// when it is staged, such as line-ending conversion, shows up here as a difference.
///
/// With `engine_attributes`, the engine keeps Git LFS lines in the root attributes file
/// that SVN does not have. That one path is then compared between the commit and the
/// checkout, where the engine's lines have already been added to SVN's.
pub(super) fn commit_difference(
    repo_path: &Path,
    commit: &str,
    content: &RevisionContent,
    engine_attributes: bool,
) -> Result<Option<String>, String> {
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| format!("cannot open the Git checkout: {error}"))?;
    let tree = git2::Oid::from_str(commit)
        .and_then(|oid| repo.find_commit(oid))
        .and_then(|commit| commit.tree())
        .map_err(|error| format!("cannot read Git commit {commit}: {error}"))?;
    let written: BTreeSet<&str> = content
        .files
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    if engine_attributes
        && (written.contains(ROOT_ATTRIBUTES)
            || content
                .deleted_files
                .iter()
                .any(|path| path == ROOT_ATTRIBUTES))
    {
        let committed = match tree.get_path(Path::new(ROOT_ATTRIBUTES)) {
            Ok(entry) => Some(
                repo.find_blob(entry.id())
                    .map_err(|error| format!("cannot read '{ROOT_ATTRIBUTES}': {error}"))?
                    .content()
                    .to_vec(),
            ),
            Err(_) => None,
        };
        let in_checkout = match std::fs::read(repo_path.join(ROOT_ATTRIBUTES)) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("cannot read '{ROOT_ATTRIBUTES}': {error}")),
        };
        if committed != in_checkout {
            return Ok(Some(format!(
                "'{ROOT_ATTRIBUTES}' in the Git commit differs from SVN's with the engine's LFS lines"
            )));
        }
    }
    let engine_owned = |path: &str| engine_attributes && path == ROOT_ATTRIBUTES;
    for (path, node) in &content.files {
        if engine_owned(path) {
            continue;
        }
        let Ok(entry) = tree.get_path(Path::new(path)) else {
            return Ok(Some(format!("'{path}' is missing from the Git commit")));
        };
        if let Some(target) =
            link_target(node).map_err(|error| format!("'{path}' could not be compared: {error}"))?
        {
            // An SVN link is a Git link whose blob is the target.
            if entry.filemode() != 0o120000 {
                return Ok(Some(format!(
                    "'{path}' is a link in SVN and is in the Git commit with mode {:o}",
                    entry.filemode()
                )));
            }
            let blob = repo.find_blob(entry.id()).map_err(|error| {
                format!("'{path}' could not be read from the Git commit: {error}")
            })?;
            if blob.content() != target.as_slice() {
                return Ok(Some(format!(
                    "the link '{path}' in the Git commit does not hold the target SVN stores"
                )));
            }
            continue;
        }
        let svn_mode = if content.executable.contains(path) {
            0o100755
        } else {
            0o100644
        };
        // Where the revision decides the mode, Git must hold SVN's. Elsewhere the
        // file keeps whichever regular-file mode Git already had.
        let mode_ok = if content.mode_from_svn.contains(path) {
            entry.filemode() == svn_mode
        } else {
            matches!(entry.filemode(), 0o100644 | 0o100755)
        };
        if !mode_ok {
            return Ok(Some(format!(
                "'{path}' is in the Git commit with mode {:o}, and SVN holds it as {svn_mode:o}",
                entry.filemode()
            )));
        }
        if entry.kind() != Some(git2::ObjectType::Blob) {
            return Ok(Some(format!("'{path}' is not a file in the Git commit")));
        }
        let blob = repo
            .find_blob(entry.id())
            .map_err(|error| format!("'{path}' could not be read from the Git commit: {error}"))?;
        if !blob_holds(blob.content(), node)
            .map_err(|error| format!("'{path}' could not be compared: {error}"))?
        {
            return Ok(Some(format!(
                "'{path}' in the Git commit does not hold the bytes SVN stores"
            )));
        }
    }
    for path in &content.deleted_files {
        if written.contains(path.as_str()) || engine_owned(path) {
            continue;
        }
        // A file replaced by a directory of the same name is gone as a file.
        if tree
            .get_path(Path::new(path))
            .is_ok_and(|entry| entry.kind() != Some(git2::ObjectType::Tree))
        {
            return Ok(Some(format!(
                "'{path}' was deleted in SVN and is still in the Git commit"
            )));
        }
    }
    Ok(None)
}

/// Read `commit` and the checkout back against the exported SVN content.
///
/// Returns the first difference in words. `Ok(())` means the commit holds the revision
/// (see [`commit_difference`]), the checkout holds SVN's bytes, and Git reports the
/// checkout equal to the commit.
pub(super) fn verify_revision_commit(
    repo_path: &Path,
    commit: &str,
    content: &RevisionContent,
    engine_attributes: bool,
) -> Result<(), String> {
    if let Some(difference) = commit_difference(repo_path, commit, content, engine_attributes)? {
        return Err(difference);
    }
    for (path, node) in &content.files {
        if engine_attributes && path == ROOT_ATTRIBUTES {
            continue;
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

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn content_of(export: tempfile::TempDir, files: &[(&str, &[u8])]) -> RevisionContent {
        let files = files
            .iter()
            .enumerate()
            .map(|(index, (path, bytes))| {
                let node = export.path().join(format!("f{index}"));
                std::fs::write(&node, bytes).unwrap();
                (path.to_string(), node)
            })
            .collect();
        RevisionContent {
            _export: export,
            files,
            executable: BTreeSet::new(),
            mode_from_svn: BTreeSet::new(),
            deleted_files: Vec::new(),
            deleted_dirs: Vec::new(),
        }
    }

    /// Git's executable bit follows SVN's where the revision adds the file or changes
    /// its properties, and is left alone by an edit of content.
    #[cfg(unix)]
    #[test]
    fn the_executable_bit_follows_svn() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        let script = repo.path().join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\necho one\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(repo.path().join("plain.sh"), b"#!/bin/sh\n").unwrap();
        git(repo.path(), &["add", "run.sh", "plain.sh"]);
        git(repo.path(), &["commit", "-q", "-m", "seed"]);
        let head = git(repo.path(), &["rev-parse", "HEAD"]);

        // SVN: run.sh changes content only and SVN does not mark it executable;
        // plain.sh gains the bit by a property change with the same bytes; new.sh
        // is added without the bit.
        let mut content = content_of(
            tempfile::tempdir().unwrap(),
            &[
                ("run.sh", b"#!/bin/sh\necho two\n"),
                ("plain.sh", b"#!/bin/sh\n"),
                ("new.sh", b"#!/bin/sh\n"),
            ],
        );
        content.executable.insert("plain.sh".to_string());
        content.mode_from_svn.insert("plain.sh".to_string());
        content.mode_from_svn.insert("new.sh".to_string());
        let difference = commit_difference(repo.path(), &head, &content, false).unwrap();
        assert!(difference.is_some(), "a mode-only change is a difference");
        let mut created = WrittenPaths::default();
        write_revision_content(repo.path(), &content, &mut created).unwrap();
        stage_written_paths(repo.path(), &content).unwrap();
        assert!(checkout_differs(repo.path()).unwrap());
        git(repo.path(), &["commit", "-q", "-m", "from svn"]);
        let commit = git(repo.path(), &["rev-parse", "HEAD"]);
        verify_revision_commit(repo.path(), &commit, &content, false).unwrap();
        let listing = git(repo.path(), &["ls-tree", "HEAD"]);
        assert!(listing
            .lines()
            .any(|l| l.starts_with("100755 blob") && l.ends_with("\trun.sh")));
        assert!(listing
            .lines()
            .any(|l| l.starts_with("100644 blob") && l.ends_with("\tnew.sh")));
        assert!(listing
            .lines()
            .any(|l| l.starts_with("100755 blob") && l.ends_with("\tplain.sh")));
    }

    /// The Git LFS pointer for exactly SVN's bytes is accepted; any other pointer is not.
    #[test]
    fn an_lfs_pointer_is_accepted_only_for_the_same_bytes() {
        use sha2::Digest;
        let export = tempfile::tempdir().unwrap();
        let node = export.path().join("big.bin");
        let bytes = vec![7u8; 4096];
        std::fs::write(&node, &bytes).unwrap();
        let pointer = |oid: &str, size: usize| {
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
                .into_bytes()
        };
        let oid = hex::encode(sha2::Sha256::digest(&bytes));
        assert!(blob_holds(&pointer(&oid, bytes.len()), &node).unwrap());
        assert!(!blob_holds(&pointer(&oid, bytes.len() + 1), &node).unwrap());
        assert!(!blob_holds(&pointer(&"0".repeat(64), bytes.len()), &node).unwrap());
        assert!(blob_holds(&bytes, &node).unwrap());
    }

    /// A commit that carries no SVN revision content (decided conflict content)
    /// is checked like any other: a changed file under a Git LFS rule must be a
    /// complete pointer with its object in the local store, which is then named
    /// for upload, and a file committed whole there is refused.
    #[test]
    fn a_commit_without_revision_content_still_names_its_lfs_objects() {
        if !crate::lfs::git_lfs_available_for_test("a_commit_without_revision_content") {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.name", "Fixture"]);
        git(
            repo.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(repo.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::write(
            repo.path().join(".gitattributes"),
            "*.bin filter=lfs -text\n",
        )
        .unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-q", "-m", "rule"]);

        // Without Git LFS's filter the decided content is committed whole.
        std::fs::write(repo.path().join("decided.bin"), b"decided content\n").unwrap();
        std::fs::write(repo.path().join("notes.txt"), b"version https://git-lfs.github.com/spec/v1\noid sha256:0000000000000000000000000000000000000000000000000000000000000000\nsize 1\n").unwrap();
        git(
            repo.path(),
            &[
                "-c",
                "filter.lfs.clean=",
                "-c",
                "filter.lfs.process=",
                "-c",
                "filter.lfs.required=false",
                "add",
                ".",
            ],
        );
        git(repo.path(), &["commit", "-q", "-m", "whole"]);
        let whole = git(repo.path(), &["rev-parse", "HEAD"]);
        match committed_lfs_objects(repo.path(), whole.trim(), None, &[]) {
            Err(LfsCommitRefusal::NotPointer(reason)) => {
                assert!(reason.contains("decided.bin"), "{reason}")
            }
            _ => panic!("a file committed whole under an LFS rule was accepted"),
        }

        // With it, the commit holds the pointer and the object is local. The
        // text file that holds pointer text is under no rule: it names nothing.
        git(repo.path(), &["reset", "-q", "--hard", "HEAD~1"]);
        crate::lfs::ensure_bridge_lfs(repo.path(), None).unwrap();
        std::fs::write(repo.path().join("decided.bin"), b"decided content\n").unwrap();
        std::fs::write(repo.path().join("notes.txt"), b"version https://git-lfs.github.com/spec/v1\noid sha256:0000000000000000000000000000000000000000000000000000000000000000\nsize 1\n").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-q", "-m", "pointer"]);
        let pointer = git(repo.path(), &["rev-parse", "HEAD"]);
        let oids = committed_lfs_objects(repo.path(), pointer.trim(), None, &[])
            .unwrap_or_else(|_| panic!("the pointer commit was refused"));
        assert_eq!(
            oids,
            vec![hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                b"decided content\n"
            ))]
        );
    }

    /// An SVN link is a Git link with the same target, whatever the target is, and a
    /// path can change between a file and a link.
    #[cfg(unix)]
    #[test]
    fn an_exported_link_is_written_as_a_link() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("was-file"), b"text\n").unwrap();
        std::os::unix::fs::symlink("old target", repo.path().join("was-link")).unwrap();
        git(repo.path(), &["add", "was-file", "was-link"]);
        git(repo.path(), &["commit", "-q", "-m", "seed"]);
        let outside = tempfile::tempdir().unwrap();
        let canary = outside.path().join("canary");
        std::fs::write(&canary, b"outside").unwrap();

        let export = tempfile::tempdir().unwrap();
        let link = |name: &str, target: &Path| {
            let node = export.path().join(name);
            std::os::unix::fs::symlink(target, &node).unwrap();
            node
        };
        let files = vec![
            (
                "dir/link".to_string(),
                link("f0", Path::new("../target file")),
            ),
            ("absolute".to_string(), link("f1", &canary)),
            ("was-file".to_string(), link("f2", Path::new("missing"))),
            ("was-link".to_string(), {
                let node = export.path().join("f3");
                std::fs::write(&node, b"now a file\n").unwrap();
                node
            }),
        ];
        let content = RevisionContent {
            _export: export,
            files,
            executable: BTreeSet::new(),
            mode_from_svn: ["was-link".to_string()].into(),
            deleted_files: Vec::new(),
            deleted_dirs: Vec::new(),
        };
        let head = git(repo.path(), &["rev-parse", "HEAD"]);
        assert!(commit_difference(repo.path(), &head, &content, false)
            .unwrap()
            .is_some());
        let mut created = WrittenPaths::default();
        write_revision_content(repo.path(), &content, &mut created).unwrap();
        let written = repo.path().join("dir/link");
        assert_eq!(
            std::fs::read_link(&written).unwrap(),
            Path::new("../target file")
        );
        assert_eq!(
            std::fs::read_link(repo.path().join("absolute")).unwrap(),
            canary
        );
        assert_eq!(
            std::fs::read_link(repo.path().join("was-file")).unwrap(),
            Path::new("missing")
        );
        assert!(std::fs::symlink_metadata(repo.path().join("was-link"))
            .unwrap()
            .is_file());
        stage_written_paths(repo.path(), &content).unwrap();
        git(repo.path(), &["commit", "-q", "-m", "links"]);
        let commit = git(repo.path(), &["rev-parse", "HEAD"]);
        verify_revision_commit(repo.path(), &commit, &content, false).unwrap();
        let listing = git(repo.path(), &["ls-tree", "-r", "HEAD"]);
        for name in ["dir/link", "absolute", "was-file"] {
            assert!(
                listing
                    .lines()
                    .any(|l| l.starts_with("120000 blob") && l.ends_with(&format!("\t{name}"))),
                "{name} in {listing}"
            );
        }
        assert!(listing
            .lines()
            .any(|l| l.starts_with("100644 blob") && l.ends_with("\twas-link")));
        assert_eq!(
            git(repo.path(), &["cat-file", "blob", "HEAD:dir/link"]),
            "../target file"
        );
        assert_eq!(std::fs::read(&canary).unwrap(), b"outside");

        // The same link text as a regular file is not the link.
        git(repo.path(), &["rm", "-q", "--cached", "dir/link"]);
        std::fs::remove_file(&written).unwrap();
        std::fs::write(&written, b"../target file").unwrap();
        git(repo.path(), &["add", "dir/link"]);
        git(repo.path(), &["commit", "-q", "-m", "as a file"]);
        let as_file = git(repo.path(), &["rev-parse", "HEAD"]);
        assert!(commit_difference(repo.path(), &as_file, &content, false)
            .unwrap()
            .is_some_and(|difference| difference.contains("is a link in SVN")));
    }

    /// A checkout that cannot hold links refuses an SVN link instead of writing text.
    #[cfg(unix)]
    #[test]
    fn a_link_is_refused_where_the_checkout_cannot_hold_one() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "core.symlinks", "false"]);
        let export = tempfile::tempdir().unwrap();
        let node = export.path().join("f0");
        std::os::unix::fs::symlink("target", &node).unwrap();
        let content = RevisionContent {
            _export: export,
            files: vec![("link".to_string(), node)],
            executable: BTreeSet::new(),
            mode_from_svn: BTreeSet::new(),
            deleted_files: Vec::new(),
            deleted_dirs: Vec::new(),
        };
        let mut created = WrittenPaths::default();
        let error = write_revision_content(repo.path(), &content, &mut created).unwrap_err();
        assert!(error.to_string().contains("core.symlinks"), "{error}");
        assert!(std::fs::symlink_metadata(repo.path().join("link")).is_err());
    }

    /// Nothing is written through a link in the checkout.
    #[cfg(unix)]
    #[test]
    fn a_linked_directory_in_the_checkout_is_refused() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("out")).unwrap();
        let content = content_of(tempfile::tempdir().unwrap(), &[("out/escaped.txt", b"x")]);
        let mut created = WrittenPaths::default();
        assert!(write_revision_content(repo.path(), &content, &mut created).is_err());
        assert!(!outside.path().join("escaped.txt").exists());
    }
}
