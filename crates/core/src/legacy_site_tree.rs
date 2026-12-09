//! The site verifier's own comparison of one SVN snapshot with one Git tree.
//!
//! Pair refresh compares trees for a merge it is about to prepare and accepts
//! only a narrow set of names and properties. A site that ran for years holds
//! ordinary files outside that set. This comparison asks only what the upgrade
//! needs: do the two sides hold the same paths, each of the same kind, with
//! the bytes the current engine compares?
//!
//! * A path is its bytes. No name is refused for its characters. The few
//!   names the engine itself never writes are refused by name.
//! * SVN content is read in stored form, with the engine's own export:
//!   keywords unexpanded, `svn:eol-style native` as LF, links as links. This
//!   is what the engine holds against Git after the upgrade.
//! * `.gitattributes` and `.gitignore` are files like any other.
//! * Properties stay in SVN, as in ordinary Team sync. `svn:externals` is the
//!   exception: the engine holds a pair that carries one.
//! * A directory without files exists only in SVN. Git cannot hold it and the
//!   engine does not look at it. It is reported, not refused.
//! * A file whose bytes are equal and whose executable bit differs is reported
//!   as a class of its own. The engine changes the bit only where a change
//!   decides it, so the difference stays as it is and nothing is flipped.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::{ObjectType, Oid, Repository};
use serde::Serialize;

use crate::legacy_site_recovery::SiteRefusal;
use crate::pair_refresh::svn_visibility::{observe_subtree, VisibleSvnCheckout};
use crate::svn::operand::validate_relative_path;
use crate::svn::{SvnClient, SvnInfo};

/// How many paths a report names.
pub const PATH_SAMPLE: usize = 20;

/// Some paths of one class, and how many there are in all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PathList {
    pub total: usize,
    /// The first [`PATH_SAMPLE`] in path order.
    pub sample: Vec<String>,
}

impl PathList {
    pub(crate) fn of(paths: impl IntoIterator<Item = String>) -> Self {
        let mut list = Self::default();
        for path in paths {
            list.push(path);
        }
        list
    }

    fn push(&mut self, path: String) {
        self.total += 1;
        if self.sample.len() < PATH_SAMPLE {
            self.sample.push(path);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// A refusal that names the paths it is about.
#[derive(Debug, Clone)]
pub struct TreeRefusal {
    pub reason: SiteRefusal,
    pub paths: PathList,
}

impl std::fmt::Display for TreeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason.name())
    }
}

impl std::error::Error for TreeRefusal {}

fn refuse(reason: SiteRefusal, paths: impl IntoIterator<Item = String>) -> anyhow::Error {
    anyhow::Error::new(TreeRefusal {
        reason,
        paths: PathList::of(paths),
    })
}

struct SvnNode {
    link: bool,
    executable: bool,
    /// The exported node holding the stored bytes, or the link.
    node: PathBuf,
    /// The Git blob name of the stored bytes or of the link's target.
    blob: Oid,
}

/// One SVN branch at one revision, as the engine reads it.
pub(crate) struct SvnSnapshot {
    _checkout: VisibleSvnCheckout,
    _export: tempfile::TempDir,
    revision: i64,
    node_count: usize,
    files: BTreeMap<String, SvnNode>,
    /// Directories that hold no file at any depth, outermost only.
    empty_directories: Vec<String>,
    /// How many nodes carry each property.
    properties: BTreeMap<String, usize>,
}

fn stored_bytes(node: &Path, link: bool) -> std::io::Result<Vec<u8>> {
    if !link {
        return std::fs::read(node);
    }
    let target = std::fs::read_link(node)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(target.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    Ok(target.to_string_lossy().into_owned().into_bytes())
}

fn executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Whether the engine writes this path. It refuses a name with a control
/// character, a backslash or a colon, a `.git` or `.svn` component, and a
/// link named like a file Git reads for its own rules.
fn engine_writes(path: &str, link: bool) -> bool {
    validate_relative_path(path).is_ok()
        && !(link && crate::import_links::is_git_control_name(path))
}

fn walk_export(
    root: &Path,
    relative: &str,
    files: &mut BTreeMap<String, SvnNode>,
    directories: &mut BTreeSet<String>,
    unsupported: &mut Vec<String>,
) -> Result<()> {
    let directory = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            unsupported.push(format!(
                "{relative}/{}",
                name.to_string_lossy().escape_debug()
            ));
            continue;
        };
        let path = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        let meta = std::fs::symlink_metadata(entry.path())?;
        let link = meta.file_type().is_symlink();
        if meta.is_dir() {
            if validate_relative_path(&path).is_err() {
                unsupported.push(path);
                continue;
            }
            directories.insert(path.clone());
            walk_export(root, &path, files, directories, unsupported)?;
        } else if link || meta.is_file() {
            if !engine_writes(&path, link) {
                unsupported.push(path);
                continue;
            }
            let bytes = stored_bytes(&entry.path(), link)?;
            files.insert(
                path,
                SvnNode {
                    link,
                    executable: executable(&meta),
                    node: entry.path(),
                    blob: Oid::hash_object(ObjectType::Blob, &bytes)?,
                },
            );
        } else {
            unsupported.push(path);
        }
    }
    Ok(())
}

/// The properties set on the nodes of the branch itself: how many nodes carry
/// each name, and the nodes that carry `svn:externals`. Properties a
/// directory above the branch hands down are not the branch's content.
fn branch_properties(xml: &str, url: &str) -> Result<(BTreeMap<String, usize>, Vec<String>)> {
    let document = roxmltree::Document::parse(xml)?;
    anyhow::ensure!(
        document.root_element().has_tag_name("properties"),
        "missing SVN property evidence"
    );
    let below = format!("{url}/");
    let mut counts = BTreeMap::new();
    let mut externals = Vec::new();
    for target in document
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("target"))
    {
        let path = target
            .attribute("path")
            .context("unnamed property target")?;
        let relative = if path == url {
            ""
        } else if let Some(relative) = path.strip_prefix(&below) {
            relative
        } else {
            continue;
        };
        for property in target.children().filter(|n| n.has_tag_name("property")) {
            let name = property.attribute("name").context("unnamed property")?;
            *counts.entry(name.to_owned()).or_default() += 1;
            if name == "svn:externals" {
                // A URL names each component percent-encoded.
                let shown = relative
                    .split('/')
                    .map(|part| {
                        crate::svn::operand::decode_url_component(part)
                            .unwrap_or_else(|_| part.to_owned())
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                externals.push(if shown.is_empty() { ".".into() } else { shown });
            }
        }
    }
    Ok((counts, externals))
}

/// Read the branch at `revision`: its properties, a complete pristine
/// checkout as proof that no node is hidden from the registered credential,
/// and the engine's stored-form export for the content.
pub(crate) async fn read_svn_snapshot(
    client: &SvnClient,
    expected: &SvnInfo,
    revision: i64,
) -> Result<SvnSnapshot> {
    let xml = client.tree_properties_at_rev(revision).await?;
    let (properties, externals) = branch_properties(&xml, client.url())?;
    if !externals.is_empty() {
        return Err(refuse(SiteRefusal::SvnExternalsPresent, externals));
    }
    let checkout = observe_subtree(client, revision)
        .await
        .context(SiteRefusal::SvnTreeIncomplete)?;
    let pinned = checkout.info();
    anyhow::ensure!(
        pinned.uuid == expected.uuid
            && pinned.url == expected.url
            && pinned.root_url == expected.root_url,
        "pegged SVN snapshot identity differs"
    );
    let export = tempfile::Builder::new()
        .prefix("reposync-site-stored-")
        .tempdir()?;
    let root = export.path().join("tree");
    client.export_exact("", revision, &root).await?;
    let mut files = BTreeMap::new();
    let mut directories = BTreeSet::new();
    let mut unsupported = Vec::new();
    walk_export(&root, "", &mut files, &mut directories, &mut unsupported)?;
    if !unsupported.is_empty() {
        unsupported.sort();
        return Err(refuse(SiteRefusal::PathNameUnsupported, unsupported));
    }
    // The export and the checkout are the same revision of the same path.
    // Every node of one is a node of the other.
    anyhow::ensure!(
        files.len() + directories.len() + 1 == checkout.node_count(),
        SiteRefusal::SvnTreeIncomplete
    );
    let holds_file = |directory: &str| {
        let below = format!("{directory}/");
        files
            .range::<String, _>(&below..)
            .next()
            .is_some_and(|(path, _)| path.starts_with(&below))
    };
    let empty: BTreeSet<&String> = directories.iter().filter(|d| !holds_file(d)).collect();
    let empty_directories = empty
        .iter()
        .filter(|d| {
            d.rsplit_once('/')
                .is_none_or(|(parent, _)| !empty.contains(&parent.to_owned()))
        })
        .map(|d| (*d).clone())
        .collect();
    Ok(SvnSnapshot {
        node_count: checkout.node_count(),
        _checkout: checkout,
        _export: export,
        revision,
        files,
        empty_directories,
        properties,
    })
}

/// What one comparison found when the two sides hold the same content.
#[derive(Debug, Clone)]
pub(crate) struct TreeMatch {
    pub files: usize,
    /// Equal bytes, executable in exactly one side. Each names the side.
    pub executable_only: Vec<(String, &'static str)>,
}

struct GitNode {
    mode: i32,
    blob: Oid,
}

fn walk_git(
    repo: &Repository,
    tree: &git2::Tree<'_>,
    prefix: &str,
    files: &mut BTreeMap<String, GitNode>,
    unsupported: &mut Vec<String>,
) -> Result<()> {
    for entry in tree.iter() {
        let Ok(name) = std::str::from_utf8(entry.name_bytes()) else {
            unsupported.push(format!(
                "{prefix}{}",
                String::from_utf8_lossy(entry.name_bytes()).escape_debug()
            ));
            continue;
        };
        let path = format!("{prefix}{name}");
        match entry.filemode() {
            0o040000 => {
                if validate_relative_path(&path).is_err() {
                    unsupported.push(path);
                    continue;
                }
                let subtree = repo.find_tree(entry.id())?;
                walk_git(repo, &subtree, &format!("{path}/"), files, unsupported)?;
            }
            mode @ (0o100644 | 0o100664 | 0o100755 | 0o120000) => {
                if !engine_writes(&path, mode == 0o120000) {
                    unsupported.push(path);
                    continue;
                }
                files.insert(
                    path,
                    GitNode {
                        mode,
                        blob: entry.id(),
                    },
                );
            }
            // A submodule, or a mode Git itself does not write.
            _ => unsupported.push(path),
        }
    }
    Ok(())
}

impl SvnSnapshot {
    pub(crate) fn revision(&self) -> i64 {
        self.revision
    }
    pub(crate) fn node_count(&self) -> usize {
        self.node_count
    }
    pub(crate) fn empty_directories(&self) -> &[String] {
        &self.empty_directories
    }
    pub(crate) fn properties(&self) -> &BTreeMap<String, usize> {
        &self.properties
    }

    /// Compare with one Git tree. A difference is an error that names the
    /// paths, each with its class. With `read_bytes`, every file is also
    /// compared byte for byte with its blob and not by blob name alone.
    pub(crate) fn compare(
        &self,
        repo: &Repository,
        tree: Oid,
        differs: SiteRefusal,
        read_bytes: bool,
    ) -> Result<TreeMatch> {
        let mut git = BTreeMap::new();
        let mut unsupported = Vec::new();
        walk_git(repo, &repo.find_tree(tree)?, "", &mut git, &mut unsupported)?;
        if !unsupported.is_empty() {
            unsupported.sort();
            return Err(refuse(SiteRefusal::GitEntryUnsupported, unsupported));
        }
        let mut differences = Vec::new();
        let mut executable_only = Vec::new();
        for (path, svn) in &self.files {
            let Some(node) = git.get(path) else {
                differences.push((path.clone(), "only in SVN"));
                continue;
            };
            let git_link = node.mode == 0o120000;
            if svn.link != git_link {
                differences.push((
                    path.clone(),
                    if svn.link {
                        "a link in SVN and a file in Git"
                    } else {
                        "a file in SVN and a link in Git"
                    },
                ));
                continue;
            }
            let same = svn.blob == node.blob
                && (!read_bytes
                    || stored_bytes(&svn.node, svn.link)? == repo.find_blob(node.blob)?.content());
            if !same {
                differences.push((path.clone(), "content differs"));
                continue;
            }
            let git_executable = node.mode == 0o100755;
            if !svn.link && svn.executable != git_executable {
                executable_only.push((
                    path.clone(),
                    if git_executable {
                        "executable in Git only"
                    } else {
                        "executable in SVN only"
                    },
                ));
            }
        }
        for path in git.keys().filter(|path| !self.files.contains_key(*path)) {
            differences.push((path.clone(), "only in Git"));
        }
        if !differences.is_empty() {
            differences.sort();
            return Err(refuse(
                differs,
                differences
                    .into_iter()
                    .map(|(path, class)| format!("{class}: {path}")),
            ));
        }
        Ok(TreeMatch {
            files: self.files.len(),
            executable_only,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_list_counts_everything_and_names_the_first_twenty() {
        let list = PathList::of((0..25).map(|n| format!("f{n:02}")));
        assert_eq!(list.total, 25);
        assert_eq!(list.sample.len(), PATH_SAMPLE);
        assert_eq!(list.sample[19], "f19");
        assert!(PathList::default().is_empty());
    }

    #[test]
    fn only_the_branch_s_own_properties_are_counted_and_externals_are_named() {
        let url = "file:///svn/repo/trunk";
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<properties>
<target path="file:///svn/repo">
<inherited_property name="svn:auto-props">*.c = svn:eol-style=native</inherited_property>
</target>
<target path="file:///svn/repo/trunk">
<property name="svn:mergeinfo">/branches/x:1-2</property>
<property name="svn:ignore">*.o</property>
</target>
<target path="file:///svn/repo/trunk/a%20b/c+@%C3%A9.txt">
<property name="svn:keywords">Id</property>
</target>
<target path="file:///svn/repo/trunk-2/other">
<property name="svn:externals">^/x x</property>
</target>
</properties>"#;
        let (counts, externals) = branch_properties(xml, url).unwrap();
        assert_eq!(
            counts.into_iter().collect::<Vec<_>>(),
            [
                ("svn:ignore".to_owned(), 1),
                ("svn:keywords".to_owned(), 1),
                ("svn:mergeinfo".to_owned(), 1)
            ]
        );
        assert!(externals.is_empty());
        let xml = r#"<properties>
<target path="file:///svn/repo/trunk"><property name="svn:externals">^/x x</property></target>
<target path="file:///svn/repo/trunk/a%20b/d%C3%A9"><property name="svn:externals">^/y y</property></target>
</properties>"#;
        let (_, externals) = branch_properties(xml, url).unwrap();
        assert_eq!(externals, [".", "a b/dé"]);
    }

    #[test]
    fn the_engine_s_own_name_rules_decide_what_is_unsupported() {
        for path in [
            "Release Notes.txt",
            "c++.txt",
            "a@b.txt",
            "naïve/é.txt",
            ".gitattributes",
            "d/.gitignore",
        ] {
            assert!(engine_writes(path, false), "{path}");
        }
        assert!(engine_writes("link to notes", true));
        for path in ["a\\b", "a:b", "x/.git/config", ".svn/entries", "tab\there"] {
            assert!(!engine_writes(path, false), "{path}");
        }
        assert!(!engine_writes("d/.gitattributes", true));
    }
}
