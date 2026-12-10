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
//! * The installed full import wrote files with `svn export`, which expands
//!   keywords. A file that carries `svn:keywords` and whose Git bytes become
//!   the stored bytes when the keywords are put back in unexpanded form is a
//!   class of its own, "keyword expanded in Git". At the branch tip it is a
//!   difference: the two sides do not hold the same bytes. At the fork of a
//!   copied branch, which is an old commit nobody can change, it is accepted
//!   and counted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::{ObjectType, Oid, Repository};
use serde::Serialize;
use sha2::{Digest, Sha256};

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
    /// The value of `svn:keywords` for each file that carries it.
    keywords: BTreeMap<String, String>,
    /// Each `svn:auto-props` rule in force for the branch, with the
    /// directory that carries it.
    auto_props: Vec<String>,
    /// The content fingerprint of the whole branch (`fingerprint`).
    fingerprint: Option<[u8; 32]>,
}

/// What to do with a file whose Git bytes are the stored SVN bytes with
/// keywords expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpandedKeywords {
    /// A difference of its own class.
    Differ,
    /// Accepted and listed.
    Accept,
}

/// The names a `svn:keywords` value turns on, as they appear in a file.
fn keyword_names(property: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for token in property.split_whitespace() {
        let group: &[&str] = match token.to_ascii_lowercase().as_str() {
            "lastchangedrevision" | "rev" | "revision" => {
                &["LastChangedRevision", "Revision", "Rev"]
            }
            "lastchangeddate" | "date" => &["LastChangedDate", "Date"],
            "lastchangedby" | "author" => &["LastChangedBy", "Author"],
            "headurl" | "url" => &["HeadURL", "URL"],
            "id" => &["Id"],
            "header" => &["Header"],
            _ => {
                // A keyword the company defined: `Name=format`.
                if let Some((name, _)) = token.split_once('=') {
                    if !name.is_empty() {
                        names.push(name);
                    }
                }
                continue;
            }
        };
        names.extend_from_slice(group);
    }
    names
}

/// The text between the two `$` of one keyword, in unexpanded form, when it
/// is a keyword that is turned on.
fn contracted(inner: &[u8], names: &[&str]) -> Option<Vec<u8>> {
    names.iter().find_map(|name| {
        let rest = inner.strip_prefix(name.as_bytes())?;
        match rest {
            [] => Some(inner.to_vec()),
            // Fixed width: `$Rev:: 42   $` is stored as `$Rev::      $`.
            [b':', b':', b' ', .., b' ' | b'#'] | [b':', b':', b' '] => {
                let mut out = name.as_bytes().to_vec();
                out.extend_from_slice(b"::");
                out.resize(inner.len(), b' ');
                Some(out)
            }
            [b':', b' ', .., b' '] | [b':', b' '] => Some(name.as_bytes().to_vec()),
            _ => None,
        }
    })
}

/// `bytes` with every expanded keyword put back in the form SVN stores. SVN
/// recognizes a keyword on one line, at most 255 bytes long.
pub(crate) fn contract_keywords(bytes: &[u8], property: &str) -> Vec<u8> {
    let names = keyword_names(property);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        out.push(bytes[at]);
        if bytes[at] != b'$' {
            at += 1;
            continue;
        }
        let limit = bytes.len().min(at + 255);
        let close = bytes[at + 1..limit]
            .iter()
            .position(|b| matches!(b, b'$' | b'\n' | b'\r'))
            .map(|offset| at + 1 + offset)
            .filter(|close| bytes[*close] == b'$');
        match close.and_then(|close| Some((close, contracted(&bytes[at + 1..close], &names)?))) {
            Some((close, stored)) => {
                out.extend_from_slice(&stored);
                out.push(b'$');
                at = close + 1;
            }
            // The next `$` may open a keyword of its own.
            None => at += 1,
        }
    }
    out
}

/// A fingerprint of one directory: the names below it, whether each is a
/// file, a link or a directory, and the Git blob name of each file's bytes.
/// The executable bit is left out, and so are the bytes of a file that
/// carries `svn:keywords`, because the comparison accepts a difference in
/// either. Two trees the comparison finds equal have the same fingerprint, so
/// a Git tree with another fingerprint differs and need not be compared.
/// A directory that holds no file has none, as in Git.
#[derive(Default)]
struct Level {
    /// Name, kind and blob name. An empty blob name stands for any bytes.
    entries: Vec<(Vec<u8>, u8, Vec<u8>)>,
}

impl Level {
    fn finish(mut self) -> Option<[u8; 32]> {
        if self.entries.is_empty() {
            return None;
        }
        self.entries.sort();
        let mut hash = Sha256::new();
        for (name, kind, id) in &self.entries {
            hash.update((name.len() as u64).to_be_bytes());
            hash.update(name);
            hash.update([*kind, id.len() as u8]);
            hash.update(id);
        }
        Some(hash.finalize().into())
    }
}

fn svn_fingerprint(
    files: &BTreeMap<String, SvnNode>,
    keywords: &BTreeMap<String, String>,
) -> Option<[u8; 32]> {
    // The files in path order, one open directory level for each component.
    let mut open: Vec<(String, Level)> = vec![(String::new(), Level::default())];
    let close = |open: &mut Vec<(String, Level)>| {
        let (path, level) = open.pop().expect("an open level");
        if let Some(id) = level.finish() {
            let name = path.rsplit('/').next().unwrap_or(&path).as_bytes().to_vec();
            if let Some((_, parent)) = open.last_mut() {
                parent.entries.push((name, b'd', id.to_vec()));
            }
        }
    };
    for (path, node) in files {
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        while open.len() > 1 {
            let current = &open.last().expect("an open level").0;
            if directory == current
                || directory
                    .strip_prefix(current.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                break;
            }
            close(&mut open);
        }
        loop {
            let current = open.last().expect("an open level").0.clone();
            if directory == current {
                break;
            }
            let rest = if current.is_empty() {
                directory
            } else {
                &directory[current.len() + 1..]
            };
            let next = rest.split('/').next().unwrap_or(rest);
            let below = if current.is_empty() {
                next.to_owned()
            } else {
                format!("{current}/{next}")
            };
            open.push((below, Level::default()));
        }
        let name = path.rsplit('/').next().unwrap_or(path).as_bytes().to_vec();
        let entry = if node.link {
            (name, b'l', node.blob.as_bytes().to_vec())
        } else if keywords.contains_key(path) {
            (name, b'f', Vec::new())
        } else {
            (name, b'f', node.blob.as_bytes().to_vec())
        };
        open.last_mut()
            .expect("an open level")
            .1
            .entries
            .push(entry);
    }
    while open.len() > 1 {
        close(&mut open);
    }
    open.pop().and_then(|(_, level)| level.finish())
}

/// Fingerprints of Git trees, kept for every subtree seen: successive
/// commits share most of their directories.
#[derive(Default)]
pub(crate) struct GitFingerprints {
    seen: HashMap<(Oid, String), Option<[u8; 32]>>,
}

impl GitFingerprints {
    fn of(
        &mut self,
        repo: &Repository,
        tree: Oid,
        prefix: &str,
        keywords: &BTreeMap<String, String>,
    ) -> Result<Option<[u8; 32]>> {
        let key = (tree, prefix.to_owned());
        if let Some(known) = self.seen.get(&key) {
            return Ok(*known);
        }
        let mut level = Level::default();
        for entry in repo.find_tree(tree)?.iter() {
            let name = entry.name_bytes().to_vec();
            let path = std::str::from_utf8(&name)
                .ok()
                .map(|name| format!("{prefix}{name}"));
            let item = match (entry.filemode(), path) {
                (0o040000, Some(path)) => {
                    match self.of(repo, entry.id(), &format!("{path}/"), keywords)? {
                        Some(id) => (name, b'd', id.to_vec()),
                        None => continue,
                    }
                }
                (0o100644 | 0o100664 | 0o100755, Some(path)) if keywords.contains_key(&path) => {
                    (name, b'f', Vec::new())
                }
                (0o100644 | 0o100664 | 0o100755, Some(_)) => {
                    (name, b'f', entry.id().as_bytes().to_vec())
                }
                (0o120000, Some(_)) => (name, b'l', entry.id().as_bytes().to_vec()),
                // Nothing in SVN matches a submodule or a name that is not text.
                (mode, _) => (name, b'o', mode.to_be_bytes().to_vec()),
            };
            level.entries.push(item);
        }
        let id = level.finish();
        self.seen.insert(key, id);
        Ok(id)
    }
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

#[derive(Debug, Default)]
struct BranchProperties {
    /// How many nodes of the branch carry each property.
    counts: BTreeMap<String, usize>,
    /// The nodes that carry `svn:externals`.
    externals: Vec<String>,
    /// The value of `svn:keywords` for each node that carries it.
    keywords: BTreeMap<String, String>,
    /// Each `svn:auto-props` rule set on the branch, a directory in it or a
    /// directory above it, as `<directory in the repository>: <rule>`.
    auto_props: Vec<String>,
}

/// A URL path below `base` as plain text. A URL names each component
/// percent-encoded.
fn decoded(relative: &str) -> String {
    relative
        .split('/')
        .map(|part| {
            crate::svn::operand::decode_url_component(part).unwrap_or_else(|_| part.to_owned())
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The properties set on the nodes of the branch itself: how many nodes carry
/// each name, the nodes that carry `svn:externals` and `svn:keywords`.
/// Properties a directory above the branch hands down are not the branch's
/// content. Of those only `svn:auto-props` is kept, to be shown.
fn branch_properties(xml: &str, url: &str, root_url: &str) -> Result<BranchProperties> {
    let document = roxmltree::Document::parse(xml)?;
    anyhow::ensure!(
        document.root_element().has_tag_name("properties"),
        "missing SVN property evidence"
    );
    let below = format!("{url}/");
    let mut found = BranchProperties::default();
    let mut rules = BTreeSet::new();
    let mut auto_props = |target: &str, value: &str| {
        let directory = match target.strip_prefix(root_url) {
            Some("") => "/".to_owned(),
            Some(path) => decoded(path),
            None => target.to_owned(),
        };
        for rule in value.lines().map(str::trim).filter(|rule| !rule.is_empty()) {
            rules.insert(format!("{directory}: {rule}"));
        }
    };
    for target in document
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("target"))
    {
        let path = target
            .attribute("path")
            .context("unnamed property target")?;
        for property in target.children().filter(|n| {
            (n.has_tag_name("inherited_property") || n.has_tag_name("property"))
                && n.attribute("name") == Some("svn:auto-props")
        }) {
            auto_props(path, property.text().unwrap_or_default());
        }
        let relative = if path == url {
            ""
        } else if let Some(relative) = path.strip_prefix(&below) {
            relative
        } else {
            continue;
        };
        for property in target.children().filter(|n| n.has_tag_name("property")) {
            let name = property.attribute("name").context("unnamed property")?;
            *found.counts.entry(name.to_owned()).or_default() += 1;
            if name == "svn:externals" {
                let shown = decoded(relative);
                found
                    .externals
                    .push(if shown.is_empty() { ".".into() } else { shown });
            } else if name == "svn:keywords" {
                found.keywords.insert(
                    decoded(relative),
                    property.text().unwrap_or_default().to_owned(),
                );
            }
        }
    }
    found.auto_props = rules.into_iter().collect();
    Ok(found)
}

/// The `svn:auto-props` rules in force for the branch at `revision`, each
/// with the directory that carries it: the branch, a directory in it, or a
/// directory above it up to the repository root.
pub(crate) async fn read_auto_props(
    client: &SvnClient,
    expected: &SvnInfo,
    revision: i64,
) -> Result<Vec<String>> {
    let xml = client.tree_properties_at_rev(revision).await?;
    Ok(branch_properties(&xml, client.url(), &expected.root_url)?.auto_props)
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
    let BranchProperties {
        counts: properties,
        externals,
        keywords,
        auto_props,
    } = branch_properties(&xml, client.url(), &expected.root_url)?;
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
        fingerprint: svn_fingerprint(&files, &keywords),
        files,
        empty_directories,
        properties,
        keywords,
        auto_props,
    })
}

/// What one comparison found when the two sides hold the same content.
#[derive(Debug, Clone)]
pub(crate) struct TreeMatch {
    pub files: usize,
    /// Equal bytes, executable in exactly one side. Each names the side.
    pub executable_only: Vec<(String, &'static str)>,
    /// Files whose Git bytes are the stored bytes with keywords expanded.
    /// Empty unless the comparison accepts them.
    pub keyword_expanded: Vec<String>,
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
    pub(crate) fn auto_props(&self) -> &[String] {
        &self.auto_props
    }

    /// Whether `compare` can find this Git tree equal. False is certain:
    /// the tree differs. True is not: `compare` decides.
    pub(crate) fn may_equal(
        &self,
        repo: &Repository,
        tree: Oid,
        seen: &mut GitFingerprints,
    ) -> Result<bool> {
        Ok(seen.of(repo, tree, "", &self.keywords)? == self.fingerprint)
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
        expanded: ExpandedKeywords,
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
        let mut keyword_expanded = Vec::new();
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
                // The installed full import wrote keywords in expanded form.
                let only_keywords = match self.keywords.get(path) {
                    Some(property) if !svn.link => {
                        contract_keywords(repo.find_blob(node.blob)?.content(), property)
                            == stored_bytes(&svn.node, false)?
                    }
                    _ => false,
                };
                if !only_keywords {
                    differences.push((path.clone(), "content differs"));
                    continue;
                }
                if expanded == ExpandedKeywords::Differ {
                    differences.push((path.clone(), "keyword expanded in Git"));
                    continue;
                }
                keyword_expanded.push(path.clone());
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
            keyword_expanded,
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
        let found = branch_properties(xml, url, "file:///svn/repo").unwrap();
        assert_eq!(
            found.counts.into_iter().collect::<Vec<_>>(),
            [
                ("svn:ignore".to_owned(), 1),
                ("svn:keywords".to_owned(), 1),
                ("svn:mergeinfo".to_owned(), 1)
            ]
        );
        assert!(found.externals.is_empty());
        // A keyword file is known by its plain path, with the property's value.
        assert_eq!(
            found.keywords.into_iter().collect::<Vec<_>>(),
            [("a b/c+@é.txt".to_owned(), "Id".to_owned())]
        );
        // A rule a directory above the branch hands down is shown with it.
        assert_eq!(found.auto_props, ["/: *.c = svn:eol-style=native"]);
        let xml = r#"<properties>
<target path="file:///svn/repo/trunk"><property name="svn:externals">^/x x</property></target>
<target path="file:///svn/repo/trunk/a%20b/d%C3%A9"><property name="svn:externals">^/y y</property></target>
</properties>"#;
        let found = branch_properties(xml, url, "file:///svn/repo").unwrap();
        assert_eq!(found.externals, [".", "a b/dé"]);
        let xml = r#"<properties>
<target path="file:///svn/repo/a%20b"><inherited_property name="svn:auto-props">*.sh = svn:executable
*.txt = svn:eol-style=native;svn:keywords=Id
</inherited_property></target>
<target path="file:///svn/repo/trunk"><property name="svn:auto-props">*.png = svn:mime-type=image/png</property></target>
</properties>"#;
        let found = branch_properties(xml, url, "file:///svn/repo").unwrap();
        assert_eq!(
            found.auto_props,
            [
                "/a b: *.sh = svn:executable",
                "/a b: *.txt = svn:eol-style=native;svn:keywords=Id",
                "/trunk: *.png = svn:mime-type=image/png"
            ]
        );
    }

    #[test]
    fn expanded_keywords_are_put_back_in_the_form_svn_stores() {
        let stored =
            b"// $Id$\n$Rev$ $Date$ $Author$ $HeadURL$ $Fixed::      $\nprice $5 and $Idle$\n";
        let expanded = b"// $Id: a.c 7 2020-01-02 03:04:05Z ann $\n$Rev: 7 $ $Date: 2020-01-02 $ $Author: ann $ $HeadURL: file:///r/trunk/a.c $ $Fixed:: 7    $\nprice $5 and $Idle$\n";
        let all = "Id Rev Date Author HeadURL Fixed=%r";
        assert_eq!(contract_keywords(expanded, all), stored);
        // The stored form stays as it is.
        assert_eq!(contract_keywords(stored, all), stored);
        // Only the keywords the property turns on, under each of their names.
        assert_eq!(
            contract_keywords(b"$Id: x $ $Revision: 7 $ $LastChangedBy: ann $", "revision"),
            b"$Id: x $ $Revision$ $LastChangedBy: ann $"
        );
        assert_eq!(
            contract_keywords(b"$LastChangedDate: d $ $URL: u $", "Date url"),
            b"$LastChangedDate$ $URL$"
        );
        // A keyword does not span lines, and other text between two `$` stays.
        for text in [
            b"$Id: a\nb $".as_slice(),
            b"$Id:x$",
            b"$Identity: x $",
            b"cost $Id",
            b"$ $Id: x",
        ] {
            assert_eq!(contract_keywords(text, "Id"), text);
        }
        assert_eq!(contract_keywords(b"$x $Id: y $ z$", "Id"), b"$x $Id$ z$");
        assert_eq!(
            contract_keywords(b"$Rev:: 12345#$", "Rev"),
            b"$Rev::       $"
        );
    }

    #[test]
    fn a_git_tree_with_another_fingerprint_than_the_svn_files_differs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let blob = |body: &[u8]| repo.blob(body).unwrap();
        let tree = |entries: &[(&str, Oid, i32)]| {
            let mut builder = repo.treebuilder(None).unwrap();
            for (name, id, mode) in entries {
                builder.insert(name, *id, *mode).unwrap();
            }
            builder.write().unwrap()
        };
        let svn = |entries: &[(&str, &[u8], bool)]| -> BTreeMap<String, SvnNode> {
            entries
                .iter()
                .map(|(path, body, link)| {
                    let node = SvnNode {
                        link: *link,
                        executable: false,
                        node: PathBuf::new(),
                        blob: Oid::hash_object(ObjectType::Blob, body).unwrap(),
                    };
                    ((*path).to_owned(), node)
                })
                .collect()
        };
        let keywords: BTreeMap<String, String> = [("src/ver.c".to_owned(), "Id".to_owned())].into();
        let files = svn(&[
            ("a.txt", b"a", false),
            ("a-b/x", b"x", false),
            ("a/b/c.txt", b"c", false),
            ("a/d", b"a.txt", true),
            ("src/ver.c", b"$Id$", false),
            ("z", b"z", false),
        ]);
        let expected = svn_fingerprint(&files, &keywords);
        assert!(expected.is_some());
        let git = |ver: &[u8], run_mode: i32, extra: bool| {
            let b = tree(&[("c.txt", blob(b"c"), 0o100644)]);
            let a = tree(&[("b", b, 0o040000), ("d", blob(b"a.txt"), 0o120000)]);
            let ab = tree(&[("x", blob(b"x"), run_mode)]);
            let src = tree(&[("ver.c", blob(ver), 0o100644)]);
            let empty = tree(&[]);
            let mut root = vec![
                ("a.txt", blob(b"a"), 0o100644),
                ("a-b", ab, 0o040000),
                ("a", a, 0o040000),
                ("src", src, 0o040000),
                ("z", blob(b"z"), 0o100644),
                // Git may hold a tree without files. SVN's side has no such entry.
                ("hollow", empty, 0o040000),
            ];
            if extra {
                root.push(("module", blob(b""), 0o160000));
            }
            tree(&root)
        };
        let mut seen = GitFingerprints::default();
        let mut of = |tree: Oid| seen.of(&repo, tree, "", &keywords).unwrap();
        // The executable bit and the bytes of a keyword file do not count.
        assert_eq!(of(git(b"$Id$", 0o100644, false)), expected);
        assert_eq!(of(git(b"$Id: ver.c 7 $", 0o100755, false)), expected);
        // Anything else does: a link for a file, other bytes, another entry.
        assert_ne!(of(git(b"$Id$", 0o120000, false)), expected);
        assert_ne!(of(git(b"$Id$", 0o100644, true)), expected);
        let other = svn(&[("a.txt", b"other", false)]);
        assert_ne!(svn_fingerprint(&other, &keywords), expected);
        assert_eq!(svn_fingerprint(&BTreeMap::new(), &keywords), None);
        assert_eq!(of(tree(&[])), None);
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
