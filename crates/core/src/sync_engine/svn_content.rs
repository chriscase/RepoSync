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

/// The mode of a Git submodule entry (a gitlink): a commit of another
/// repository, named at a path.
const GITLINK_MODE: u32 = 0o160000;

/// The path of the Git submodule entry that `path` names or lies inside, as
/// the index holds it.
///
/// An SVN-derived commit never adds, removes or changes such an entry, and
/// writes nothing below one: SVN has nothing that corresponds to it, and the
/// Git commit that introduced it was held and then skipped by a person.
fn gitlink_at_or_above<'a>(index: &git2::Index, path: &'a str) -> Option<&'a str> {
    let mut candidate = path;
    loop {
        if index
            .get_path(Path::new(candidate), 0)
            .is_some_and(|entry| entry.mode == GITLINK_MODE)
        {
            return Some(candidate);
        }
        candidate = &candidate[..candidate.rfind('/')?];
    }
}

fn inside_submodule(path: &str, gitlink: &str) -> std::io::Error {
    io_error(if path == gitlink {
        format!(
            "'{path}' is a file in SVN and a Git submodule in Git; an SVN revision does not replace a submodule"
        )
    } else {
        format!(
            "'{path}' lies inside the Git submodule '{gitlink}'; an SVN revision does not write into a submodule"
        )
    })
}

/// Write the revision into the checkout at `repo_path`.
///
/// Nothing is written through a link, and nothing at or below a Git submodule
/// entry: such a revision is refused before anything is written. A file Git does not track is never removed, and it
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
    for (path, _) in &content.files {
        if let Some(gitlink) = gitlink_at_or_above(&index, path) {
            return Err(inside_submodule(path, gitlink));
        }
    }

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
                    // Only a file or a link Git tracks is this revision's to
                    // remove, never a submodule entry.
                    if !meta.is_dir()
                        && tracked(&index, path)
                        && gitlink_at_or_above(&index, path).is_none()
                    {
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
        // The directory of a submodule entry is the entry's own, empty as it
        // is in this checkout: removing it would make Git report the entry as
        // deleted. Nothing at or below one is this revision's to remove.
        if gitlink_at_or_above(&index, dir).is_some() {
            continue;
        }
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

/// Stage exactly the named paths and nothing else: `remove` leaves the index,
/// then `add` is staged from the checkout.
///
/// The names are data, never patterns or options. Removals are index entries
/// named on standard input, NUL-separated (`git update-index --force-remove`),
/// so a name is matched whole and a path Git does not hold is left alone.
/// Additions are literal pathspecs read the same way, and forced: an ignore
/// rule in Git must not keep a file SVN holds out of the commit. Removals
/// come first, so that a path that changes between a file and a directory is
/// free before its replacement is staged.
///
/// No other path is looked at. Whatever else the working tree holds, and
/// whatever Git's stat cache or a clean filter would make of it, stays out of
/// the index.
///
/// A Git submodule entry is never touched. A removal that names one, or a
/// path inside one, is left out: the entry stays, and the read-back of the
/// commit then reports the path as still there. An addition at or inside one
/// is refused before the index is changed.
pub(super) fn stage_exact_paths(
    repo_path: &Path,
    remove: &[&str],
    add: &[&str],
) -> std::io::Result<()> {
    // Read from disk: the index may have been written by `git` since any
    // earlier handle was opened.
    let index = git2::Repository::open(repo_path)
        .and_then(|repo| repo.index())
        .map_err(|error| io_error(format!("cannot read the Git index: {error}")))?;
    for path in add {
        if let Some(gitlink) = gitlink_at_or_above(&index, path) {
            return Err(inside_submodule(path, gitlink));
        }
    }
    let remove: Vec<&str> = remove
        .iter()
        .copied()
        .filter(|path| gitlink_at_or_above(&index, path).is_none())
        .collect();
    drop(index);
    let list = |paths: &[&str]| {
        let mut list = Vec::new();
        for path in paths {
            list.extend_from_slice(path.as_bytes());
            list.push(0);
        }
        list
    };
    if !remove.is_empty() {
        git_output(
            repo_path,
            &["update-index", "--force-remove", "-z", "--stdin"],
            Some(&list(&remove)),
        )?;
    }
    if !add.is_empty() {
        git_output(
            repo_path,
            &[
                "--literal-pathspecs",
                "add",
                "--force",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            Some(&list(add)),
        )?;
    }
    Ok(())
}

/// Whether a file or a link, and not a directory, is at `path` in the checkout.
fn checkout_holds_file(repo_path: &Path, path: &str) -> bool {
    std::fs::symlink_metadata(repo_path.join(path)).is_ok_and(|meta| !meta.is_dir())
}

/// Stage what the revision changed, and only that: the files it wrote, the
/// files it deleted, and the root attributes file when the revision touched it
/// or `attributes_edited` says the engine wrote a Git LFS rule into it for
/// this revision. The attributes file is staged as the checkout has it, with
/// the engine's lines, or removed when the checkout has none.
pub(super) fn stage_revision_paths(
    repo_path: &Path,
    content: &RevisionContent,
    attributes_edited: bool,
) -> std::io::Result<()> {
    let mut remove: Vec<&str> = content.deleted_files.iter().map(String::as_str).collect();
    let mut add: Vec<&str> = content
        .written_paths()
        .filter(|path| *path != ROOT_ATTRIBUTES)
        .collect();
    if attributes_edited || content.touches_root_attributes() {
        if checkout_holds_file(repo_path, ROOT_ATTRIBUTES) {
            remove.retain(|path| *path != ROOT_ATTRIBUTES);
            add.push(ROOT_ATTRIBUTES);
        } else if !remove.contains(&ROOT_ATTRIBUTES) {
            remove.push(ROOT_ATTRIBUTES);
        }
    }
    stage_exact_paths(repo_path, &remove, &add)
}

/// Stage decided conflict content: each named path as the checkout now has
/// it, or its removal where the checkout holds no file there.
pub(super) fn stage_decided_paths(repo_path: &Path, paths: &[String]) -> std::io::Result<()> {
    let (add, remove): (Vec<&str>, Vec<&str>) = paths
        .iter()
        .map(String::as_str)
        .partition(|path| checkout_holds_file(repo_path, path));
    stage_exact_paths(repo_path, &remove, &add)
}

/// Whether the index differs from the checkout's commit: whether what was
/// staged leaves anything to commit. The working tree is not consulted.
pub(super) fn index_differs(repo_path: &Path) -> std::io::Result<bool> {
    Ok(!git_output(
        repo_path,
        &["diff", "--cached", "--no-renames", "--name-only", "-z"],
        None,
    )?
    .is_empty())
}

/// The first path at which `commit`'s tree differs from its parent's and that
/// is not in `expected`, in words. `None` means the commit changed nothing but
/// expected paths: every other path holds the entry its parent holds, the same
/// blob with the same mode.
///
/// A Git submodule entry that the commit adds, removes or changes is reported
/// even at a path in `expected`: no commit made from SVN changes one.
///
/// Trees are compared, not the checkout or the index, and no rename is
/// inferred: a moved file is one path gone and another one new.
pub(super) fn unexpected_commit_change(
    repo_path: &Path,
    commit: &str,
    expected: &BTreeSet<&str>,
) -> Result<Option<String>, String> {
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| format!("cannot open the Git checkout: {error}"))?;
    let commit_object = git2::Oid::from_str(commit)
        .and_then(|oid| repo.find_commit(oid))
        .map_err(|error| format!("cannot read Git commit {commit}: {error}"))?;
    let read = |error: git2::Error| format!("cannot read Git commit {commit}: {error}");
    let tree = commit_object.tree().map_err(read)?;
    let parent_tree = match commit_object.parent_count() {
        0 => None,
        _ => Some(
            commit_object
                .parent(0)
                .and_then(|parent| parent.tree())
                .map_err(read)?,
        ),
    };
    let diff = repo
        .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
        .map_err(|error| format!("cannot compare Git commit {commit} with its parent: {error}"))?;
    for delta in diff.deltas() {
        for file in [delta.old_file(), delta.new_file()] {
            let Some(bytes) = file.path_bytes() else {
                continue;
            };
            if file.mode() == git2::FileMode::Commit {
                return Ok(Some(format!(
                    "the Git commit changes the Git submodule entry at '{}', which an SVN revision never changes",
                    String::from_utf8_lossy(bytes)
                )));
            }
            let Ok(path) = std::str::from_utf8(bytes) else {
                return Ok(Some(format!(
                    "the Git commit changes '{}', a path this SVN revision did not change",
                    String::from_utf8_lossy(bytes)
                )));
            };
            if !expected.contains(path) {
                return Ok(Some(format!(
                    "the Git commit changes '{path}', a path this SVN revision did not change"
                )));
            }
        }
    }
    Ok(None)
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
/// SVN revision or decided conflict content), must be a complete pointer, or
/// empty, which Git LFS stores as it is. Each pointer's object must be in the checkout's local LFS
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
    // Everything else the commit changed under a Git LFS rule: decided conflict
    // content, or, for a commit read back without its SVN content (a push that
    // is resumed), the revision's own files. Their objects go to the remote
    // with the others.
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

/// Why the Git LFS objects of a push could not be listed.
#[derive(Debug)]
pub(super) enum UnpublishedLfsError {
    /// The commit the remote branch is at is not in the checkout's object
    /// store, so what the push would publish cannot be told. Nothing is wrong
    /// with any Git LFS object: the commit has to be fetched first.
    PublishedTipUnknown(String),
    /// A commit to publish could not be read, or holds a file under a Git LFS
    /// rule that is not a pointer with its object in the local store.
    Refused(String),
}

/// The Git LFS objects of every commit that a push of `tip` to `branch` on
/// `remote` publishes, when the remote branch is at `published` (empty when
/// it does not exist yet), each commit read with [`committed_lfs_objects`].
///
/// The commits are those reachable from `tip` and not from `published`. When
/// the branch is new there is no `published` to stop at, and the walk stops
/// instead at the checkout's remote-tracking refs of the other branches of
/// `remote`: Git moves such a ref only to a commit it fetched from the remote
/// or the remote accepted, so those commits and their objects are already
/// there. The pushed branch's own tracking ref is not used. Only a remote
/// with no branch known at all makes the walk read the whole history.
pub(super) fn unpublished_lfs_objects(
    repo_path: &Path,
    tip: &str,
    published: &str,
    remote: &str,
    branch: &str,
) -> Result<Vec<String>, UnpublishedLfsError> {
    let refused = UnpublishedLfsError::Refused;
    let repo = git2::Repository::open(repo_path)
        .map_err(|error| refused(format!("cannot open the Git checkout: {error}")))?;
    let walk_error =
        |error: git2::Error| refused(format!("cannot list the commits to publish: {error}"));
    let mut walk = repo.revwalk().map_err(walk_error)?;
    walk.push(git2::Oid::from_str(tip).map_err(walk_error)?)
        .map_err(walk_error)?;
    if published.is_empty() {
        let own = format!("refs/remotes/{remote}/{branch}");
        let tracking = repo
            .references_glob(&format!("refs/remotes/{remote}/*"))
            .map_err(walk_error)?;
        for reference in tracking {
            let reference = reference.map_err(walk_error)?;
            if reference.name() == Some(own.as_str()) {
                continue;
            }
            // A symbolic ref (the remote's HEAD) names a branch listed here too.
            let known = reference
                .target()
                .filter(|commit| repo.find_commit(*commit).is_ok());
            if let Some(commit) = known {
                walk.hide(commit).map_err(walk_error)?;
            }
        }
    } else {
        let known = git2::Oid::from_str(published)
            .ok()
            .filter(|oid| repo.find_commit(*oid).is_ok());
        let Some(known) = known else {
            return Err(UnpublishedLfsError::PublishedTipUnknown(format!(
                "Git commit {published}, which the remote branch is at, is not in the bridge checkout"
            )));
        };
        walk.hide(known).map_err(walk_error)?;
    }
    let mut oids = BTreeSet::new();
    for commit in walk {
        let commit = commit.map_err(walk_error)?.to_string();
        match committed_lfs_objects(repo_path, &commit, None, &[]) {
            Ok(found) => oids.extend(found),
            Err(
                LfsCommitRefusal::NotPointer(reason)
                | LfsCommitRefusal::SvnHoldsPointerText(reason),
            ) => return Err(refused(format!("Git commit {commit}: {reason}"))),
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
/// (see [`commit_difference`]), the commit changes no path but the ones the revision
/// changed (see [`unexpected_commit_change`]), the checkout holds SVN's bytes, and Git
/// reports the checkout equal to the commit.
///
/// `also_changed` names what the engine itself may have changed besides the files
/// the revision wrote or deleted: paths with decided conflict content, and the root
/// attributes file when the engine wrote a Git LFS rule for this revision. Every
/// other path must be in the commit exactly as in its parent, whatever the working
/// tree holds.
///
/// A file the commit did not change may show as modified without anyone having
/// changed it: one under a Git LFS rule, or under a line-ending rule, that was
/// stored before the rule ([`crate::lfs::status_is_only_stored_bytes`]). That is
/// tolerated for a path outside the revision, which holds its committed bytes on
/// both sides, and never for one of the revision's own.
pub(super) fn verify_revision_commit(
    repo_path: &Path,
    commit: &str,
    content: &RevisionContent,
    engine_attributes: bool,
    also_changed: &[String],
) -> Result<(), String> {
    if let Some(difference) = commit_difference(repo_path, commit, content, engine_attributes)? {
        return Err(difference);
    }
    let expected: BTreeSet<&str> = content
        .written_paths()
        .chain(content.deleted_files.iter().map(String::as_str))
        .chain(also_changed.iter().map(String::as_str))
        .collect();
    if let Some(difference) = unexpected_commit_change(repo_path, commit, &expected)? {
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
    checkout_equals_commit(repo_path, &expected)
}

/// Git reports the checkout equal to its commit, but for files outside
/// `expected` that hold exactly their committed bytes (Git reports such a file
/// when a rule that converts it came into force after it was stored).
fn checkout_equals_commit(repo_path: &Path, expected: &BTreeSet<&str>) -> Result<(), String> {
    let status = git_output(
        repo_path,
        &["status", "--porcelain", "-z", "--untracked-files=no"],
        None,
    )
    .map_err(|error| format!("cannot compare the checkout with the new commit: {error}"))?;
    if status.is_empty() {
        return Ok(());
    }
    let entries: Vec<&[u8]> = status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .collect();
    let outside_revision = entries.iter().all(|entry| {
        entry
            .get(3..)
            .and_then(|path| std::str::from_utf8(path).ok())
            .is_some_and(|path| !expected.contains(path))
    });
    if outside_revision && crate::lfs::status_is_only_stored_bytes(repo_path, &status) {
        return Ok(());
    }
    Err(format!(
        "the Git checkout differs from the new commit: {}",
        String::from_utf8_lossy(entries.first().copied().unwrap_or_default())
    ))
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
        stage_revision_paths(repo.path(), &content, false).unwrap();
        assert!(index_differs(repo.path()).unwrap());
        git(repo.path(), &["commit", "-q", "-m", "from svn"]);
        let commit = git(repo.path(), &["rev-parse", "HEAD"]);
        verify_revision_commit(repo.path(), &commit, &content, false, &[]).unwrap();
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
        stage_revision_paths(repo.path(), &content, false).unwrap();
        git(repo.path(), &["commit", "-q", "-m", "links"]);
        let commit = git(repo.path(), &["rev-parse", "HEAD"]);
        verify_revision_commit(repo.path(), &commit, &content, false, &[]).unwrap();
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

    fn tree_entry(repo: &Path, rev: &str, path: &str) -> String {
        git(repo, &["ls-tree", rev, "--", &format!(":(literal){path}")])
    }

    /// A revision that deletes files, removes a directory and adds files with
    /// awkward names stages exactly those paths. Everything else the checkout
    /// holds (an edited tracked file, an untracked file, a file whose name is
    /// a pattern that would match others) stays out of the commit.
    #[test]
    fn staging_takes_exactly_the_paths_the_revision_changed() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.join("gone dir/sub")).unwrap();
        for (path, bytes) in [
            ("gone dir/a.txt", "a\n"),
            ("gone dir/sub/b.txt", "b\n"),
            ("-old", "dash\n"),
            ("a1.txt", "one\n"),
            ("ab.txt", "two\n"),
            ("bystander.txt", "as committed\n"),
            ("was-file", "file\n"),
        ] {
            std::fs::write(root.join(path), bytes).unwrap();
        }
        git(root, &["add", "--all"]);
        git(root, &["commit", "-q", "-m", "seed"]);
        let parent = git(root, &["rev-parse", "HEAD"]);

        // Not the revision's: a tracked file somebody edited, and a stray file.
        std::fs::write(root.join("bystander.txt"), "edited in the checkout\n").unwrap();
        std::fs::write(root.join("stray.txt"), "untracked\n").unwrap();

        let odd = [
            "-n",
            "--all",
            "a*.txt",
            "sp ace/[x]?.txt",
            "!bang #hash",
            "caf\u{e9}/na\u{ef}ve \u{2603}.txt",
            "was-file/now-inside.txt",
        ];
        let files: Vec<(&str, &[u8])> = odd.iter().map(|path| (*path, &b"new\n"[..])).collect();
        let mut content = content_of(tempfile::tempdir().unwrap(), &files);
        content.deleted_files = vec![
            "gone dir/a.txt".to_string(),
            "gone dir/sub/b.txt".to_string(),
            "-old".to_string(),
            "was-file".to_string(),
            "never-in-git.txt".to_string(),
        ];
        content.deleted_dirs = vec!["gone dir/sub".to_string(), "gone dir".to_string()];
        let mut created = WrittenPaths::default();
        write_revision_content(root, &content, &mut created).unwrap();
        stage_revision_paths(root, &content, false).unwrap();
        assert!(index_differs(root).unwrap());
        git(root, &["commit", "-q", "-m", "from svn"]);
        let commit = git(root, &["rev-parse", "HEAD"]);

        let changed = Command::new("git")
            .current_dir(root)
            .args([
                "diff-tree",
                "-r",
                "--no-renames",
                "--name-only",
                "-z",
                &parent,
                &commit,
            ])
            .output()
            .unwrap();
        let mut changed: Vec<String> = changed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8(name.to_vec()).unwrap())
            .collect();
        changed.sort();
        let mut expected: Vec<String> = odd.iter().map(|path| path.to_string()).collect();
        expected.extend(
            ["gone dir/a.txt", "gone dir/sub/b.txt", "-old", "was-file"].map(str::to_string),
        );
        expected.sort();
        assert_eq!(changed, expected);
        // The pattern-like name did not take the files it would match.
        for untouched in ["a1.txt", "ab.txt", "bystander.txt"] {
            assert_eq!(
                tree_entry(root, &commit, untouched),
                tree_entry(root, &parent, untouched),
                "{untouched}"
            );
        }
        assert_eq!(tree_entry(root, &commit, "stray.txt"), "");
        assert!(!root.join("gone dir").exists());

        // The commit is the revision. The edited bystander is still a local
        // change in the checkout, which the read-back reports.
        assert_eq!(
            commit_difference(root, &commit, &content, false).unwrap(),
            None
        );
        let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
        assert_eq!(
            unexpected_commit_change(root, &commit, &expected_set).unwrap(),
            None
        );
        let refused = verify_revision_commit(root, &commit, &content, false, &[]).unwrap_err();
        assert!(
            refused.contains("differs from the new commit") && refused.contains("bystander.txt"),
            "{refused}"
        );
        git(root, &["checkout", "-q", "--", "bystander.txt"]);
        verify_revision_commit(root, &commit, &content, false, &[]).unwrap();
    }

    /// A commit that changes a path the revision did not change is refused,
    /// whichever way the path changed: content, mode, added or removed. A path
    /// the engine names as its own (decided content, its attributes edit) is
    /// accepted.
    #[test]
    fn a_commit_that_changes_another_path_is_refused() {
        for extra in ["edit", "mode", "add", "remove"] {
            let repo = tempfile::tempdir().unwrap();
            let root = repo.path();
            git(root, &["init", "-q", "-b", "main"]);
            std::fs::write(root.join("file.txt"), "one\n").unwrap();
            std::fs::write(root.join("other file.bin"), "as committed\n").unwrap();
            git(root, &["add", "--all"]);
            git(root, &["commit", "-q", "-m", "seed"]);
            let content = content_of(tempfile::tempdir().unwrap(), &[("file.txt", b"two\n")]);
            let mut created = WrittenPaths::default();
            write_revision_content(root, &content, &mut created).unwrap();
            stage_revision_paths(root, &content, false).unwrap();
            // Something else reaches the index between the write and the commit.
            let changed_path = match extra {
                "edit" => {
                    std::fs::write(root.join("other file.bin"), "rewritten\n").unwrap();
                    git(root, &["add", "--", "other file.bin"]);
                    "other file.bin"
                }
                "mode" => {
                    git(
                        root,
                        &["update-index", "--chmod=+x", "--", "other file.bin"],
                    );
                    "other file.bin"
                }
                "add" => {
                    std::fs::write(root.join("stray.txt"), "stray\n").unwrap();
                    git(root, &["add", "--", "stray.txt"]);
                    "stray.txt"
                }
                _ => {
                    git(root, &["rm", "-q", "--cached", "--", "other file.bin"]);
                    "other file.bin"
                }
            };
            git(root, &["commit", "-q", "-m", "from svn"]);
            let commit = git(root, &["rev-parse", "HEAD"]);
            let refused = verify_revision_commit(root, &commit, &content, false, &[]).unwrap_err();
            assert_eq!(
                refused,
                format!(
                    "the Git commit changes '{changed_path}', a path this SVN revision did not change"
                ),
                "{extra}"
            );
            // Named by the engine as its own, the same change is not a refusal
            // of the tree comparison.
            let expected: BTreeSet<&str> = ["file.txt", changed_path].into_iter().collect();
            assert_eq!(
                unexpected_commit_change(root, &commit, &expected).unwrap(),
                None,
                "{extra}"
            );
        }
    }

    /// A checkout whose commit holds `file.txt`, a submodule entry at `sub`
    /// and one at `dir/mod` beside `dir/a.txt`.
    fn repo_with_submodule_entries() -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        std::fs::write(root.join("dir/a.txt"), "a\n").unwrap();
        git(root, &["add", "--all"]);
        for path in ["sub", "dir/mod"] {
            let entry = format!("160000,{},{path}", "7".repeat(40));
            git(root, &["update-index", "--add", "--cacheinfo", &entry]);
            std::fs::create_dir(root.join(path)).unwrap();
        }
        git(root, &["commit", "-q", "-m", "seed"]);
        assert_eq!(git(root, &["status", "--porcelain"]), "");
        let head = git(root, &["rev-parse", "HEAD"]);
        (repo, head)
    }

    /// Exact staging never takes a submodule entry out of the index and never
    /// stages anything at or inside one, whichever caller names the path.
    #[test]
    fn staging_never_touches_a_submodule_entry() {
        let (repo, head) = repo_with_submodule_entries();
        let root = repo.path();
        let entries = git(root, &["ls-files", "--stage"]);

        // SVN deleted a file of the submodule's name, a path inside one, and
        // the files of the directory another one lives in.
        let mut content = content_of(tempfile::tempdir().unwrap(), &[("file.txt", b"two\n")]);
        content.deleted_files = vec![
            "sub".to_string(),
            "sub/inner.txt".to_string(),
            "dir/a.txt".to_string(),
            "dir/mod".to_string(),
        ];
        content.deleted_dirs = vec!["dir".to_string()];
        let mut created = WrittenPaths::default();
        write_revision_content(root, &content, &mut created).unwrap();
        stage_revision_paths(root, &content, false).unwrap();
        assert_eq!(
            git(root, &["diff", "--cached", "--name-only"]),
            "dir/a.txt\nfile.txt"
        );
        git(root, &["commit", "-q", "-m", "from svn"]);
        let commit = git(root, &["rev-parse", "HEAD"]);
        for path in ["sub", "dir/mod"] {
            assert_eq!(
                tree_entry(root, &commit, path),
                tree_entry(root, &head, path)
            );
            assert!(tree_entry(root, &commit, path).starts_with("160000 commit"));
        }
        // The read-back reports the deletion that was not made.
        assert_eq!(
            commit_difference(root, &commit, &content, false).unwrap(),
            Some("'sub' was deleted in SVN and is still in the Git commit".to_string())
        );

        // Decided conflict content at those paths: the checkout holds no file
        // there, which is a removal for any other path.
        stage_decided_paths(root, &["sub".to_string(), "dir/mod".to_string()]).unwrap();
        assert!(!index_differs(root).unwrap());

        // Nothing is staged at or inside one, and the index is left alone.
        std::fs::write(root.join("sub/x.txt"), "x\n").unwrap();
        for (add, named) in [
            ("sub/x.txt", "inside the Git submodule 'sub'"),
            ("sub", "'sub' is a file in SVN and a Git submodule in Git"),
            ("dir/mod/deep/y.txt", "inside the Git submodule 'dir/mod'"),
        ] {
            let refused = stage_exact_paths(root, &["file.txt"], &[add]).unwrap_err();
            assert!(refused.to_string().contains(named), "{add}: {refused}");
            assert!(!index_differs(root).unwrap(), "{add}");
        }
        std::fs::remove_file(root.join("sub/x.txt")).unwrap();
        assert_eq!(
            git(root, &["ls-files", "--stage"])
                .lines()
                .filter(|line| line.starts_with("160000"))
                .collect::<Vec<_>>(),
            entries
                .lines()
                .filter(|line| line.starts_with("160000"))
                .collect::<Vec<_>>()
        );
    }

    /// SVN deletes a directory where Git holds a submodule entry, or one
    /// inside it: the entry's directory stays, so Git still reports the
    /// checkout equal to its commit, and nothing is staged.
    #[test]
    fn a_deleted_directory_never_removes_a_submodule_directory() {
        let (repo, _) = repo_with_submodule_entries();
        let root = repo.path();
        std::fs::create_dir(root.join("dir/mod/deep")).unwrap();
        let mut content = content_of(tempfile::tempdir().unwrap(), &[]);
        content.deleted_files = vec!["sub/a.txt".to_string()];
        content.deleted_dirs = vec![
            "dir/mod/deep".to_string(),
            "dir/mod".to_string(),
            "sub".to_string(),
        ];
        let mut created = WrittenPaths::default();
        write_revision_content(root, &content, &mut created).unwrap();
        for kept in ["sub", "dir/mod", "dir/mod/deep"] {
            assert!(root.join(kept).is_dir(), "{kept}");
        }
        stage_revision_paths(root, &content, false).unwrap();
        assert!(!index_differs(root).unwrap());
        assert_eq!(git(root, &["status", "--porcelain"]), "");
        // A directory that is not a submodule's is still removed when empty.
        std::fs::create_dir(root.join("empty")).unwrap();
        content.deleted_dirs = vec!["empty".to_string()];
        write_revision_content(root, &content, &mut created).unwrap();
        assert!(!root.join("empty").exists());
    }

    /// A revision with a file at or inside a submodule entry is refused before
    /// anything is written, also when the submodule's directory is missing.
    #[test]
    fn nothing_is_written_at_or_inside_a_submodule_entry() {
        for (path, named) in [
            ("sub", "'sub' is a file in SVN and a Git submodule in Git"),
            ("sub/x.txt", "inside the Git submodule 'sub'"),
            ("dir/mod/x.txt", "inside the Git submodule 'dir/mod'"),
        ] {
            let (repo, _) = repo_with_submodule_entries();
            let root = repo.path();
            std::fs::remove_dir(root.join("sub")).unwrap();
            let content = content_of(
                tempfile::tempdir().unwrap(),
                &[("file.txt", b"two\n"), (path, b"from svn\n")],
            );
            let mut created = WrittenPaths::default();
            let refused = write_revision_content(root, &content, &mut created).unwrap_err();
            assert!(refused.to_string().contains(named), "{path}: {refused}");
            assert!(created.created_files.is_empty() && created.created_dirs.is_empty());
            assert_eq!(std::fs::read(root.join("file.txt")).unwrap(), b"one\n");
            assert!(!root.join("sub").exists());
        }
    }

    /// A commit that adds, removes or changes a submodule entry is refused by
    /// the tree comparison even when the path is one the revision changed.
    #[test]
    fn a_commit_that_changes_a_submodule_entry_is_refused() {
        for change in ["remove", "repoint", "add", "to-file"] {
            let (repo, _) = repo_with_submodule_entries();
            let root = repo.path();
            let path = match change {
                "remove" => {
                    git(root, &["update-index", "--force-remove", "sub"]);
                    "sub"
                }
                "repoint" => {
                    let entry = format!("160000,{},sub", "8".repeat(40));
                    git(root, &["update-index", "--cacheinfo", &entry]);
                    "sub"
                }
                "add" => {
                    let entry = format!("160000,{},new", "8".repeat(40));
                    git(root, &["update-index", "--add", "--cacheinfo", &entry]);
                    "new"
                }
                _ => {
                    std::fs::remove_dir(root.join("sub")).unwrap();
                    std::fs::write(root.join("sub"), "a file\n").unwrap();
                    git(root, &["add", "sub"]);
                    "sub"
                }
            };
            git(root, &["commit", "-q", "-m", "from svn"]);
            let commit = git(root, &["rev-parse", "HEAD"]);
            let expected: BTreeSet<&str> = [path].into_iter().collect();
            assert_eq!(
                unexpected_commit_change(root, &commit, &expected).unwrap(),
                Some(format!(
                    "the Git commit changes the Git submodule entry at '{path}', which an SVN revision never changes"
                )),
                "{change}"
            );
        }
    }

    /// What a resumed push publishes is bounded by the commit the remote
    /// branch was at. A commit the checkout does not hold is reported as
    /// that, not as a Git LFS failure; a new branch is bounded by what the
    /// remote's other branches already hold.
    #[test]
    fn the_commits_of_a_resumed_push_are_bounded_by_what_the_remote_holds() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join(ROOT_ATTRIBUTES), "*.bin filter=lfs -text\n").unwrap();
        // Under the Git LFS rule and committed whole: reading this commit for
        // its objects is a refusal, which shows whether the walk reached it.
        std::fs::write(root.join("old.bin"), "committed whole\n").unwrap();
        let no_filter = [
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.required=false",
        ];
        git(root, &[&no_filter[..], &["add", "--all"]].concat());
        git(root, &["commit", "-q", "-m", "published long ago"]);
        let published = git(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("notes.txt"), "plain\n").unwrap();
        git(root, &["add", "notes.txt"]);
        git(root, &["commit", "-q", "-m", "to publish"]);
        let tip = git(root, &["rev-parse", "HEAD"]);
        let list =
            |published: &str| unpublished_lfs_objects(root, &tip, published, "origin", "topic");

        // The remote branch is at a commit this checkout holds.
        assert_eq!(list(&published).unwrap(), Vec::<String>::new());

        // It is at a commit this checkout does not hold.
        let unknown = "9".repeat(40);
        match list(&unknown) {
            Err(UnpublishedLfsError::PublishedTipUnknown(reason)) => {
                assert!(reason.contains(&unknown), "{reason}")
            }
            other => panic!("an unknown remote tip was not reported as one: {other:?}"),
        }

        // A new branch, and nothing known of the remote: the whole history.
        match list("") {
            Err(UnpublishedLfsError::Refused(reason)) => {
                assert!(
                    reason.contains(&published) && reason.contains("old.bin"),
                    "{reason}"
                )
            }
            other => panic!("the whole history was not read: {other:?}"),
        }
        // The pushed branch's own tracking ref is no bound.
        git(root, &["update-ref", "refs/remotes/origin/topic", &tip]);
        assert!(matches!(list(""), Err(UnpublishedLfsError::Refused(_))));
        // Another branch of the same remote is; one of another remote is not.
        git(root, &["update-ref", "refs/remotes/other/main", &published]);
        assert!(matches!(list(""), Err(UnpublishedLfsError::Refused(_))));
        git(
            root,
            &["update-ref", "refs/remotes/origin/main", &published],
        );
        assert_eq!(list("").unwrap(), Vec::<String>::new());
    }

    /// The root attributes file is staged when the engine edited it for the
    /// revision, and not otherwise.
    #[test]
    fn the_attributes_file_is_staged_only_when_the_engine_edited_it() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        git(root, &["add", "--all"]);
        git(root, &["commit", "-q", "-m", "seed"]);
        let content = content_of(tempfile::tempdir().unwrap(), &[("file.txt", b"two\n")]);
        let mut created = WrittenPaths::default();
        write_revision_content(root, &content, &mut created).unwrap();
        std::fs::write(root.join(ROOT_ATTRIBUTES), "/big.bin text=auto\n").unwrap();
        stage_revision_paths(root, &content, false).unwrap();
        assert_eq!(git(root, &["diff", "--cached", "--name-only"]), "file.txt");
        stage_revision_paths(root, &content, true).unwrap();
        assert_eq!(
            git(root, &["diff", "--cached", "--name-only"]),
            ".gitattributes\nfile.txt"
        );
        git(root, &["commit", "-q", "-m", "from svn"]);
        let commit = git(root, &["rev-parse", "HEAD"]);
        let refused = verify_revision_commit(root, &commit, &content, false, &[]).unwrap_err();
        assert!(refused.contains("'.gitattributes'"), "{refused}");
        verify_revision_commit(
            root,
            &commit,
            &content,
            false,
            &[ROOT_ATTRIBUTES.to_string()],
        )
        .unwrap();
    }
}
