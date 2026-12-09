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
    if links.contains_key(".gitattributes") {
        bail!("unsupported symlink at exported .gitattributes: refusing to follow outside the export root");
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
