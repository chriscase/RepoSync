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
        // The same Git configuration Team sync runs under, so that what is
        // clean here is clean to the first sync cycle.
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

/// Commit exactly what is staged, with Git itself, and return the commit. A
/// revision that changes nothing Git holds still gets its commit, and the
/// message is kept as given.
pub(crate) fn commit_staged(
    checkout: &Path,
    message: &str,
    author: (&str, &str),
    committer: (&str, &str),
) -> Result<String> {
    use std::io::Write;
    // Git drops angle brackets and line breaks from a name instead of
    // refusing it, which would leave the commit and the stored commit map
    // naming different people.
    for (role, value) in [
        ("author name", author.0),
        ("author email", author.1),
        ("committer name", committer.0),
        ("committer email", committer.1),
    ] {
        if value.contains(['<', '>', '\n', '\r', '\0']) {
            bail!("the {role} {value:?} holds a character Git cannot keep in an identity");
        }
    }
    let mut child = std::process::Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            // No hook may change the message or the checkout, and the message
            // is stored as the UTF-8 it is.
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "i18n.commitEncoding=UTF-8",
            "commit",
            "--quiet",
            "--no-verify",
            "--allow-empty",
            "--allow-empty-message",
            "--cleanup=verbatim",
            "--file=-",
        ])
        .current_dir(checkout)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", author.0)
        .env("GIT_AUTHOR_EMAIL", author.1)
        .env_remove("GIT_AUTHOR_DATE")
        .env_remove("GIT_COMMITTER_DATE")
        .env("GIT_COMMITTER_NAME", committer.0)
        .env("GIT_COMMITTER_EMAIL", committer.1)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("git commit could not be run")?;
    if let Some(mut pipe) = child.stdin.take() {
        // If Git stops before it reads the message, its own error below
        // says why.
        let _ = pipe.write_all(message.as_bytes());
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let head = run_git(checkout, &["rev-parse", "HEAD"], None)?;
    Ok(String::from_utf8_lossy(&head).trim().to_string())
}

/// Prove that what is staged holds the checkout: every file and link in the
/// checkout is staged with the same type, executable bit and bytes (or the Git
/// LFS pointer for those bytes), nothing else is staged, and Git itself sees
/// no difference between the checkout and what is staged. The checkout was
/// verified against the SVN export before, so the commit made from this index
/// holds what SVN stores, and the first sync cycle finds the checkout clean.
/// Nothing is read through a link.
#[cfg(unix)]
pub(crate) fn verify_staged_holds_checkout(checkout: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let untracked = run_git(checkout, &["ls-files", "--others", "-z"], None)?;
    if let Some(path) = untracked
        .split(|byte| *byte == 0)
        .find(|path| !path.is_empty())
    {
        bail!(
            "'{}' is in SVN and Git does not hold it",
            String::from_utf8_lossy(path)
        );
    }
    // Git must agree that the checkout is what is staged: a filter or a rule
    // that leaves the checkout looking changed would stop sync at once.
    let unstaged = run_git(checkout, &["diff", "--name-only", "-z"], None)?;
    if let Some(path) = unstaged
        .split(|byte| *byte == 0)
        .find(|path| !path.is_empty())
    {
        bail!(
            "Git does not hold the bytes SVN stores for '{}'; a Git attribute or filter rewrites the file",
            String::from_utf8_lossy(path)
        );
    }
    let listing = run_git(checkout, &["ls-files", "--stage", "-z"], None)?;
    let mut files: Vec<(String, bool, String)> = Vec::new();
    for record in listing.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).context("a path in the commit is not UTF-8")?;
        let (meta, path) = record
            .split_once('\t')
            .context("unexpected git ls-files output")?;
        let mut fields = meta.split(' ');
        let (Some(mode), Some(oid), Some("0")) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("unexpected git ls-files output");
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
                bail!("'{path}' is staged in Git and not in the checkout");
            }
        }
        let on_disk = std::fs::symlink_metadata(&node)
            .with_context(|| format!("'{path}' is staged in Git and not in the checkout"))?;
        match mode {
            "120000" => {
                let target = on_disk
                    .file_type()
                    .is_symlink()
                    .then(|| std::fs::read_link(&node))
                    .transpose()?
                    .with_context(|| format!("'{path}' is a link in Git only"))?;
                let blob = run_git(checkout, &["cat-file", "blob", oid], None)?;
                if blob != target.as_os_str().as_bytes() {
                    bail!("the link '{path}' has another target in Git than in SVN");
                }
            }
            "100644" | "100755" => {
                if !on_disk.is_file() {
                    bail!("'{path}' is a file in Git only");
                }
                if (on_disk.permissions().mode() & 0o111 != 0) != (mode == "100755") {
                    bail!("'{path}' differs in the executable bit between Git and SVN");
                }
                files.push((path.to_string(), mode == "100755", oid.to_string()));
            }
            other => bail!("'{path}' has the unsupported type {other} in Git"),
        }
    }
    let names: Vec<u8> = files
        .iter()
        // "./" keeps Git from reading a name that starts with a quote as quoted.
        .flat_map(|(path, _, _)| {
            b"./"
                .iter()
                .copied()
                .chain(path.bytes())
                .chain(std::iter::once(b'\n'))
        })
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
                "Git does not hold the bytes SVN stores for '{path}'; a Git attribute or filter rewrites the file"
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
pub(crate) fn verify_staged_holds_checkout(_checkout: &Path) -> Result<()> {
    bail!("a Team full import cannot be verified on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_commit_keeps_the_identity_and_message_and_runs_no_hook() {
        let checkout = tempfile::tempdir().unwrap();
        let dir = checkout.path();
        run_git(dir, &["init", "--quiet"], None).unwrap();
        let hooks = dir.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for hook in ["prepare-commit-msg", "post-commit"] {
            let path = hooks.join(hook);
            std::fs::write(&path, "#!/bin/sh\necho hook >> \"${1:-hook-ran}\"\n").unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        run_git(dir, &["config", "i18n.commitEncoding", "ISO-8859-1"], None).unwrap();
        std::fs::write(dir.join("file"), "content").unwrap();
        stage_everything(dir).unwrap();

        let message = "# kept\n\ngr\u{fc}n";
        let sha =
            commit_staged(dir, message, ("Jane Doe", "jane@svn"), ("Sync", "sync@svn")).unwrap();
        let raw = run_git(dir, &["cat-file", "commit", &sha], None).unwrap();
        let raw = String::from_utf8(raw).unwrap();
        assert!(raw.contains("\nauthor Jane Doe <jane@svn> "), "{raw}");
        assert!(raw.contains("\ncommitter Sync <sync@svn> "), "{raw}");
        assert!(!raw.contains("\nencoding "), "{raw}");
        assert!(raw.ends_with(&format!("\n\n{message}")), "{raw}");
        assert!(!dir.join("hook-ran").exists());
        assert!(run_git(dir, &["status", "--porcelain"], None)
            .unwrap()
            .is_empty());

        for name in ["a>b", "a<b", "Jane <jane@x.org>", "two\nlines"] {
            let refused = commit_staged(dir, "next", (name, "x@svn"), ("Sync", "sync@svn"));
            assert!(refused.is_err(), "{name}");
        }
        let head = run_git(dir, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(String::from_utf8_lossy(&head).trim(), sha);
    }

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
