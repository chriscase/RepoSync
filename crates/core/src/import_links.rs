//! Links in a Team full import.
//!
//! The shared import copier and its verification refuse a symbolic link
//! anywhere in an SVN export or in the Git checkout, and Personal mode relies
//! on that. A Team import carries links instead: each revision's links are
//! taken out of the export before the shared code sees it, the checkout's
//! links from the previous revision are removed, and after the shared code
//! has copied and verified the regular files the links are put back as links
//! and verified by path and target.
//!
//! No function here follows a link. Trees are walked with `symlink_metadata`,
//! a link is never descended into, and a link's target is only ever read as
//! text and written as text.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::file_policy::{FilePolicy, FilePolicyDecision};
use crate::import::is_reserved_vcs_metadata;

/// Whether a path's final name is one Git reads for its own rules. Git's
/// library reads such a file through a link, so a link of that name could
/// make Git read a file outside the checkout.
pub(crate) fn is_git_control_name(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        ".gitignore" | ".gitattributes" | ".gitmodules"
    )
}

fn run_git(checkout: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .args(args)
        .current_dir(checkout)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("git {} could not be run", args[0]))?;
    let input = stdin.map(<[u8]>::to_vec);
    let mut pipe = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let (Some(mut pipe), Some(input)) = (pipe.take(), input) {
            let _ = pipe.write_all(&input);
        }
    });
    let output = child.wait_with_output()?;
    let _ = writer.join();
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// Stage the whole checkout with Git itself, ignored paths included. An
/// ignore rule that came from SVN must not keep SVN content out of Git.
pub(crate) fn stage_everything(checkout: &Path) -> Result<()> {
    run_git(
        checkout,
        &["--literal-pathspecs", "add", "--force", "--all", "--", "."],
        None,
    )
    .map(|_| ())
}

/// Prove that a commit holds the checkout: every file and link in the
/// checkout is in the commit with the same type, executable bit and bytes (or
/// the Git LFS pointer for those bytes), and the commit holds nothing else.
/// The checkout was verified against the SVN export before, so the commit then
/// holds what SVN stores. Nothing is read through a link.
#[cfg(unix)]
pub(crate) fn verify_commit_holds_checkout(checkout: &Path, commit: &str) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let untracked = run_git(checkout, &["ls-files", "--others", "-z"], None)?;
    if let Some(path) = untracked
        .split(|byte| *byte == 0)
        .find(|path| !path.is_empty())
    {
        bail!(
            "'{}' is in SVN and the Git commit does not hold it",
            String::from_utf8_lossy(path)
        );
    }
    let listing = run_git(checkout, &["ls-tree", "-r", "-z", commit], None)?;
    let mut files: Vec<(String, bool, String)> = Vec::new();
    for record in listing.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).context("a path in the commit is not UTF-8")?;
        let (meta, path) = record
            .split_once('\t')
            .context("unexpected git ls-tree output")?;
        let mut fields = meta.split(' ');
        let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
            bail!("unexpected git ls-tree output");
        };
        if path.contains('\n') {
            bail!("'{path}' holds a line break and cannot be verified");
        }
        // Each parent must be a real folder: nothing is looked up through a link.
        let mut node = checkout.to_path_buf();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            node.push(part);
            if parts.peek().is_some()
                && !std::fs::symlink_metadata(&node).is_ok_and(|meta| meta.is_dir())
            {
                bail!("'{path}' is in the Git commit and not in the checkout");
            }
        }
        let on_disk = std::fs::symlink_metadata(&node)
            .with_context(|| format!("'{path}' is in the Git commit and not in the checkout"))?;
        match mode {
            "120000" => {
                let target = on_disk
                    .file_type()
                    .is_symlink()
                    .then(|| std::fs::read_link(&node))
                    .transpose()?
                    .with_context(|| format!("'{path}' is a link in the Git commit only"))?;
                let blob = run_git(checkout, &["cat-file", "blob", oid], None)?;
                if blob != target.as_os_str().as_bytes() {
                    bail!("the link '{path}' has another target in the Git commit than in SVN");
                }
            }
            "100644" | "100755" => {
                if !on_disk.is_file() {
                    bail!("'{path}' is a file in the Git commit only");
                }
                if (on_disk.permissions().mode() & 0o111 != 0) != (mode == "100755") {
                    bail!("'{path}' differs in the executable bit between the Git commit and SVN");
                }
                files.push((path.to_string(), mode == "100755", oid.to_string()));
            }
            other => bail!("'{path}' has the unsupported type {other} in the Git commit"),
        }
    }
    let names: Vec<u8> = files
        .iter()
        .flat_map(|(path, _, _)| path.bytes().chain(std::iter::once(b'\n')))
        .collect();
    let hashed = run_git(
        checkout,
        &["hash-object", "--no-filters", "--stdin-paths"],
        Some(&names),
    )?;
    let hashed = String::from_utf8(hashed).context("unexpected git hash-object output")?;
    let hashes: Vec<&str> = hashed.lines().collect();
    if hashes.len() != files.len() {
        bail!("git hash-object answered for another number of files than asked");
    }
    for ((path, _, oid), raw) in files.iter().zip(hashes) {
        if oid == raw {
            continue;
        }
        let blob = run_git(checkout, &["cat-file", "blob", oid], None)?;
        if !crate::sync_engine::is_lfs_pointer_for(&blob, &checkout.join(path))? {
            bail!(
                "the Git commit does not hold the bytes SVN stores for '{path}'; a Git attribute in the repository rewrites the file"
            );
        }
    }
    Ok(())
}

/// Link targets by path relative to a tree's root, with `/` separators.
pub(crate) type Links = BTreeMap<String, Vec<u8>>;

#[cfg(unix)]
fn walk_links(root: &Path, dir: &Path, remove: bool, found: &mut Links) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed to read {} while looking for links", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        // Reserved names are excluded by the shared copier whatever they are.
        if is_reserved_vcs_metadata(&name) {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("failed to stat {} without following", path.display()))?;
        if meta.file_type().is_symlink() {
            let rel = path
                .strip_prefix(root)?
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .map(str::to_owned)
                        .context("a link with a name that is not UTF-8 is unsupported")
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            let target = std::fs::read_link(&path)
                .with_context(|| format!("failed to read the link '{rel}'"))?;
            found.insert(rel.clone(), target.as_os_str().as_bytes().to_vec());
            if remove {
                std::fs::remove_file(&path)
                    .with_context(|| format!("failed to remove the link '{rel}'"))?;
            }
        } else if meta.is_dir() {
            walk_links(root, &path, remove, found)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn links_below(root: &Path, remove: bool) -> Result<Links> {
    let meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("failed to stat {}", root.display()))?;
    if !meta.is_dir() {
        bail!("'{}' is not a directory", root.display());
    }
    let mut found = Links::new();
    walk_links(root, root, remove, &mut found)?;
    Ok(found)
}

/// Take every link out of an SVN export and return them. The export is then
/// free of links, as the shared copier and its verification require.
#[cfg(unix)]
pub(crate) fn take_export_links(export_root: &Path) -> Result<Links> {
    let links = links_below(export_root, true)?;
    if let Some(path) = links.keys().find(|path| is_git_control_name(path)) {
        bail!("'{path}' is a link in SVN; Git reads a file of that name for its own rules and it is not carried as a link");
    }
    Ok(links)
}

/// Remove every link from the Git checkout. They are the previous revision's
/// links, and this revision's are put back by [`lay_links`].
#[cfg(unix)]
pub(crate) fn remove_checkout_links(checkout: &Path) -> Result<()> {
    links_below(checkout, true).map(|_| ())
}

/// The links file policy lets through. A link's size is the length of its target.
pub(crate) fn admitted_links(links: &Links, policy: &FilePolicy) -> Links {
    links
        .iter()
        .filter(|(path, target)| {
            matches!(
                policy.evaluate(path, target.len() as u64),
                FilePolicyDecision::Allow | FilePolicyDecision::LfsTrack { .. }
            )
        })
        .map(|(path, target)| (path.clone(), target.clone()))
        .collect()
}

/// Put `links` into the checkout as links, then read the checkout back and
/// require exactly these links with exactly these targets.
///
/// The checkout holds no link when this runs, so every parent folder is a
/// real folder; each one is still checked without following before the link
/// is created, and creating a link never replaces what is at its path.
#[cfg(unix)]
pub(crate) fn lay_links(checkout: &Path, links: &Links) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    for (path, target) in links {
        let mut current = checkout.to_path_buf();
        let components: Vec<&str> = path.split('/').collect();
        for component in &components[..components.len() - 1] {
            current.push(component);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => bail!("the parent of the link '{path}' is not a folder in the checkout"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&current).with_context(|| {
                        format!("failed to create a folder for the link '{path}'")
                    })?;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to stat a parent of the link '{path}'"))
                }
            }
        }
        current.push(components[components.len() - 1]);
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), &current)
            .with_context(|| format!("failed to create the link '{path}' in the checkout"))?;
    }
    let present = links_below(checkout, false)?;
    if &present != links {
        let differing = present
            .keys()
            .chain(links.keys())
            .find(|path| present.get(*path) != links.get(*path))
            .cloned()
            .unwrap_or_default();
        bail!("the checkout does not hold SVN's link at '{differing}'");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn take_export_links(_export_root: &Path) -> Result<Links> {
    Ok(Links::new())
}

#[cfg(not(unix))]
pub(crate) fn remove_checkout_links(_checkout: &Path) -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn lay_links(_checkout: &Path, links: &Links) -> Result<()> {
    if !links.is_empty() {
        bail!("links cannot be imported on this platform");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn verify_commit_holds_checkout(_checkout: &Path, _commit: &str) -> Result<()> {
    bail!("a Team full import cannot be verified on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn links_are_taken_laid_and_never_followed() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "outside").unwrap();
        let export = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(export.path().join("dir/sub")).unwrap();
        std::fs::write(export.path().join("dir/file"), "file").unwrap();
        std::os::unix::fs::symlink(outside.path(), export.path().join("to-outside")).unwrap();
        std::os::unix::fs::symlink("../../etc/passwd", export.path().join("dir/sub/up")).unwrap();
        std::os::unix::fs::symlink("missing", export.path().join("dir/dangling")).unwrap();

        let links = take_export_links(export.path()).unwrap();
        assert_eq!(
            links.keys().map(String::as_str).collect::<Vec<_>>(),
            ["dir/dangling", "dir/sub/up", "to-outside"]
        );
        assert_eq!(links["dir/sub/up"], b"../../etc/passwd");
        assert!(links_below(export.path(), false).unwrap().is_empty());
        assert!(outside.path().join("secret").exists());

        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(checkout.path().join("dir/sub")).unwrap();
        // The previous revision's link, which points at a folder outside.
        std::os::unix::fs::symlink(outside.path(), checkout.path().join("old")).unwrap();
        remove_checkout_links(checkout.path()).unwrap();
        assert!(std::fs::symlink_metadata(checkout.path().join("old")).is_err());
        assert!(outside.path().join("secret").exists());

        lay_links(checkout.path(), &links).unwrap();
        assert_eq!(
            std::fs::read_link(checkout.path().join("to-outside")).unwrap(),
            outside.path()
        );
        assert!(!checkout.path().join("secret").exists());
    }

    #[test]
    fn a_link_is_not_laid_over_something_or_below_a_link() {
        let checkout = tempfile::tempdir().unwrap();
        std::fs::write(checkout.path().join("taken"), "file").unwrap();
        let mut links = Links::new();
        links.insert("taken".into(), b"x".to_vec());
        assert!(lay_links(checkout.path(), &links).is_err());
        assert_eq!(
            std::fs::read_to_string(checkout.path().join("taken")).unwrap(),
            "file"
        );

        let outside = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), checkout.path().join("d")).unwrap();
        let mut links = Links::new();
        links.insert("d/inner".into(), b"x".to_vec());
        assert!(lay_links(checkout.path(), &links).is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn a_linked_root_attributes_file_is_refused() {
        let export = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("elsewhere", export.path().join(".gitattributes")).unwrap();
        assert!(take_export_links(export.path()).is_err());
    }
}
