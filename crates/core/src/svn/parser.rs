//! Parsers for SVN XML output.

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::errors::SvnError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SvnInfo {
    pub root_url: String,
    pub uuid: String,
    pub latest_rev: i64,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SvnLogEntry {
    pub revision: i64,
    pub author: String,
    pub date: String,
    pub message: String,
    pub changed_paths: Vec<SvnChangedPath>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SvnChangedPath {
    pub action: String,
    pub path: String,
    pub copy_from_path: Option<String>,
    pub copy_from_rev: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SvnDiffEntry {
    pub kind: String,
    pub props_changed: bool,
    pub path: String,
    pub item: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvnStatusEntry {
    pub path: String,
    pub item: String,
    pub properties: String,
}

pub fn parse_svn_status_xml(xml: &str) -> Result<Vec<SvnStatusEntry>, SvnError> {
    let doc =
        roxmltree::Document::parse(xml).map_err(|e| SvnError::XmlParseError(e.to_string()))?;
    if !doc.root_element().has_tag_name("status") {
        return Err(SvnError::XmlParseError(
            "expected SVN status document".into(),
        ));
    }
    let targets: Vec<_> = doc
        .root_element()
        .children()
        .filter(|n| n.is_element())
        .collect();
    if targets.len() != 1
        || !targets[0].has_tag_name("target")
        || targets[0].attribute("path") != Some(".")
    {
        return Err(SvnError::XmlParseError(
            "status is not bound to the requested working-copy root".into(),
        ));
    }
    if targets[0]
        .children()
        .filter(|n| n.is_element())
        .any(|n| !n.has_tag_name("entry"))
    {
        return Err(SvnError::XmlParseError("unparsed status element".into()));
    }
    let mut result = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("entry")) {
        let path = node
            .attribute("path")
            .ok_or_else(|| SvnError::XmlParseError("missing status path".into()))?;
        if path != "." {
            super::operand::validate_relative_path(path)?;
        }
        if !seen.insert(path.to_owned()) {
            return Err(SvnError::XmlParseError("duplicate status path".into()));
        }
        let statuses: Vec<_> = node.children().filter(|n| n.is_element()).collect();
        if statuses.len() != 1 || !statuses[0].has_tag_name("wc-status") {
            return Err(SvnError::XmlParseError(
                "missing or ambiguous WC status".into(),
            ));
        }
        let status = statuses[0];
        let item = status
            .attribute("item")
            .ok_or_else(|| SvnError::XmlParseError("missing status item".into()))?;
        let properties = status
            .attribute("props")
            .ok_or_else(|| SvnError::XmlParseError("missing property status".into()))?;
        if !matches!(
            item,
            "normal"
                | "none"
                | "added"
                | "modified"
                | "deleted"
                | "missing"
                | "unversioned"
                | "ignored"
                | "replaced"
        ) || !matches!(properties, "none" | "normal" | "modified")
            || status.attribute("switched") == Some("true")
            || status.attribute("tree-conflicted") == Some("true")
        {
            return Err(SvnError::WorkingCopyError {
                path: path.into(),
                detail: "unsupported or conflicted SVN node".into(),
            });
        }
        result.push(SvnStatusEntry {
            path: path.into(),
            item: item.into(),
            properties: properties.into(),
        });
    }
    Ok(result)
}

pub fn parse_svn_info(xml: &str) -> Result<SvnInfo, SvnError> {
    let document =
        roxmltree::Document::parse(xml).map_err(|e| SvnError::XmlParseError(e.to_string()))?;
    if !document.root_element().has_tag_name("info") {
        return Err(SvnError::XmlParseError("expected SVN info document".into()));
    }
    debug!("parsing svn info XML ({} bytes)", xml.len());
    let url = extract_tag_content(xml, "url")
        .ok_or_else(|| SvnError::XmlParseError("missing <url> in svn info".into()))?;
    let root_url = extract_tag_content(xml, "root")
        .ok_or_else(|| SvnError::XmlParseError("missing <root> in svn info".into()))?;
    let uuid = extract_tag_content(xml, "uuid")
        .ok_or_else(|| SvnError::XmlParseError("missing <uuid> in svn info".into()))?;
    let latest_rev = extract_attribute(xml, "entry", "revision")
        .or_else(|| extract_attribute(xml, "commit", "revision"))
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| SvnError::XmlParseError("missing revision in svn info".into()))?;
    Ok(SvnInfo {
        root_url,
        uuid,
        latest_rev,
        url,
    })
}

/// Revision of the last commit that changed this path, not the repository HEAD.
pub fn parse_svn_last_changed_revision(xml: &str) -> Result<i64, SvnError> {
    extract_attribute(xml, "commit", "revision")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| SvnError::XmlParseError("missing commit revision in svn info".into()))
}

/// Parse the complete verbose history used as a publication precondition. The
/// ordinary log parser is intentionally tolerant; a proof must not drop an
/// unclosed or otherwise unparsed changed path.
pub fn parse_svn_copy_history(xml: &str) -> Result<Vec<SvnLogEntry>, SvnError> {
    parse_copy_history_entries(xml, false)
}

/// Historical verification also requests custom revision properties. Its
/// caller validates and binds those properties; the usual strict parser
/// continues to refuse that extension in its own response profile.
pub(crate) fn parse_copy_history_entries(
    xml: &str,
    with_revprops: bool,
) -> Result<Vec<SvnLogEntry>, SvnError> {
    fn malformed(detail: impl Into<String>) -> SvnError {
        SvnError::XmlParseError(detail.into())
    }
    fn named(node: roxmltree::Node<'_, '_>, name: &str) -> bool {
        node.is_element() && node.tag_name().namespace().is_none() && node.tag_name().name() == name
    }
    fn attributes(node: roxmltree::Node<'_, '_>, allowed: &[&str]) -> Result<(), SvnError> {
        if node.attributes().any(|attribute| {
            attribute.namespace().is_some() || !allowed.contains(&attribute.name())
        }) {
            return Err(malformed(
                "unsupported or namespaced copy-history attribute",
            ));
        }
        Ok(())
    }
    fn attribute<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
        node.attributes()
            .find(|attribute| attribute.namespace().is_none() && attribute.name() == name)
            .map(|attribute| attribute.value())
    }
    fn canonical_history_path(path: &str) -> bool {
        path == "/"
            || (path.starts_with('/')
                && !path.chars().any(char::is_control)
                && path
                    .split('/')
                    .skip(1)
                    .all(|part| !matches!(part, "" | "." | "..")))
    }
    fn text(node: roxmltree::Node<'_, '_>) -> Result<String, SvnError> {
        if node.children().any(|child| child.is_element()) {
            return Err(malformed("nested element in copy-history text"));
        }
        Ok(node
            .children()
            .filter(|child| child.is_text())
            .filter_map(|child| child.text())
            .collect())
    }
    fn field(entry: roxmltree::Node<'_, '_>, name: &str) -> Result<String, SvnError> {
        let nodes: Vec<_> = entry
            .children()
            .filter(|child| named(*child, name))
            .collect();
        match nodes.as_slice() {
            [] => Ok(String::new()),
            [node] => {
                attributes(*node, &[])?;
                text(*node)
            }
            _ => Err(malformed("duplicate copy-history field")),
        }
    }
    let document = roxmltree::Document::parse(xml)
        .map_err(|error| malformed(format!("invalid copy-history XML: {error}")))?;
    let root = document.root_element();
    if !named(root, "log") {
        return Err(malformed("copy history requires a log root"));
    }
    attributes(root, &[])?;
    let mut entries = Vec::new();
    for entry in root.children().filter(|child| child.is_element()) {
        if !named(entry, "logentry")
            || entry
                .children()
                .filter(|child| child.is_element())
                .any(|child| {
                    !(with_revprops && named(child, "revprops"))
                        && !["author", "date", "msg", "paths"]
                            .iter()
                            .any(|name| named(child, name))
                })
        {
            return Err(malformed("unsupported copy-history entry"));
        }
        attributes(entry, &["revision"])?;
        let revision = attribute(entry, "revision")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|revision| *revision > 0)
            .ok_or_else(|| malformed("missing or invalid copy-history revision"))?;
        let paths: Vec<_> = entry
            .children()
            .filter(|child| named(*child, "paths"))
            .collect();
        let [paths] = paths.as_slice() else {
            return Err(malformed("missing or duplicate verbose paths"));
        };
        attributes(*paths, &[])?;
        let mut changed_paths = Vec::new();
        for path in paths.children().filter(|child| child.is_element()) {
            if !named(path, "path") {
                return Err(malformed("unparsed changed-path element"));
            }
            attributes(
                path,
                &[
                    "action",
                    "copyfrom-path",
                    "copyfrom-rev",
                    "kind",
                    "text-mods",
                    "prop-mods",
                ],
            )?;
            let action = attribute(path, "action")
                .filter(|value| matches!(*value, "A" | "M" | "D" | "R"))
                .ok_or_else(|| malformed("missing or invalid changed-path action"))?;
            let copy_from_path = attribute(path, "copyfrom-path").map(str::to_owned);
            let copy_from_rev = attribute(path, "copyfrom-rev")
                .map(|value| {
                    value
                        .parse::<i64>()
                        .map_err(|_| malformed("invalid copy-from revision"))
                })
                .transpose()?;
            if copy_from_path.is_some() != copy_from_rev.is_some()
                || copy_from_path
                    .as_deref()
                    .is_some_and(|path| !canonical_history_path(path))
                || copy_from_rev.is_some_and(|revision| revision < 0)
                || (copy_from_path.is_some() && !matches!(action, "A" | "R"))
            {
                return Err(malformed("incomplete or invalid copy-from attributes"));
            }
            let path = text(path)?;
            if !canonical_history_path(&path) {
                return Err(malformed("ambiguous or non-absolute changed path"));
            }
            changed_paths.push(SvnChangedPath {
                action: action.into(),
                path,
                copy_from_path,
                copy_from_rev,
            });
        }
        if changed_paths.is_empty() {
            return Err(malformed("verbose revision has no parsed changed paths"));
        }
        entries.push(SvnLogEntry {
            revision,
            author: field(entry, "author")?,
            date: field(entry, "date")?,
            message: field(entry, "msg")?,
            changed_paths,
        });
    }
    Ok(entries)
}

/// A verbose log page is a unit of evidence. Missing elements are not
/// interchangeable with intentionally empty values.
pub fn parse_svn_log(xml: &str) -> Result<Vec<SvnLogEntry>, SvnError> {
    parse_log(xml)
}

// The message-only query deliberately does not request --verbose; with no
// <paths> requested, the same rules apply (a missing <msg> refuses).
pub(super) fn parse_message_log(xml: &str) -> Result<Vec<SvnLogEntry>, SvnError> {
    parse_log(xml)
}

fn incomplete(
    xml: &str,
    revision: Option<i64>,
    missing: &'static str,
    paths_seen: usize,
    complete_prefix: Vec<SvnLogEntry>,
) -> SvnError {
    // Redact whole authorities (even username-only or cut-off URLs) BEFORE
    // bounding the excerpt. Display never includes this or the prefix.
    let authority = regex_lite::Regex::new(r#"://[^/\s<>"?]*"#).unwrap();
    let safe = authority.replace_all(xml, "://[redacted]");
    let mut end = safe.len().min(4096);
    while !safe.is_char_boundary(end) {
        end -= 1;
    }
    SvnError::IncompleteLogEntry {
        revision,
        missing,
        paths_seen,
        raw_excerpt: safe[..end].to_owned(),
        complete_prefix,
    }
}

fn parse_log(xml: &str) -> Result<Vec<SvnLogEntry>, SvnError> {
    match roxmltree::Document::parse(xml) {
        Ok(doc) => parse_document(xml, &doc),
        Err(_) => {
            // Only retain a prefix if it independently parses up to a new
            // entry boundary. Never synthesize data for the torn entry.
            if let Some((before, tail)) = xml.rsplit_once("<logentry") {
                let prefix = format!("{before}</log>");
                if let Ok(doc) = roxmltree::Document::parse(&prefix) {
                    let entries = parse_document(xml, &doc)?;
                    let revision = tail.split_once('>').and_then(|(attrs, _)| {
                        let header = format!("<logentry{attrs}/>");
                        roxmltree::Document::parse(&header)
                            .ok()?
                            .root_element()
                            .attribute("revision")?
                            .parse()
                            .ok()
                    });
                    return Err(incomplete(
                        xml,
                        revision,
                        "xml",
                        tail.matches("</path>").count(),
                        entries,
                    ));
                }
            }
            Err(incomplete(xml, None, "xml", 0, Vec::new()))
        }
    }
}

fn parse_document(
    xml: &str,
    document: &roxmltree::Document<'_>,
) -> Result<Vec<SvnLogEntry>, SvnError> {
    if !document.root_element().has_tag_name("log") {
        return Err(incomplete(xml, None, "xml", 0, Vec::new()));
    }
    let mut entries = Vec::new();
    for entry in document
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("logentry"))
    {
        let Some(revision) = entry.attribute("revision").and_then(|v| v.parse().ok()) else {
            warn!("skipping SVN log entry with missing or unparseable revision attribute");
            continue;
        };
        let paths = entry.children().find(|n| n.has_tag_name("paths"));
        if !entry.children().any(|n| n.has_tag_name("msg")) {
            let count = paths.map_or(0, |p| {
                p.children().filter(|n| n.has_tag_name("path")).count()
            });
            return Err(incomplete(xml, Some(revision), "msg", count, entries));
        }
        // A present <msg> with no <paths> is a real empty revision (common
        // after svndumpfilter or svnsync): SVN omits <paths> when nothing
        // changed. A partial authz read drops <msg> instead, handled above.
        let field = |name| {
            entry
                .children()
                .find(|n| n.has_tag_name(name))
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let changed_paths = entry
            .descendants()
            .filter(|n| n.has_tag_name("path"))
            .map(|node| SvnChangedPath {
                action: node.attribute("action").unwrap_or("").into(),
                path: node.text().unwrap_or("").into(),
                copy_from_path: node.attribute("copyfrom-path").map(str::to_owned),
                copy_from_rev: node.attribute("copyfrom-rev").and_then(|v| v.parse().ok()),
            })
            .collect::<Vec<_>>();
        for changed in &changed_paths {
            for path in
                std::iter::once(changed.path.as_str()).chain(changed.copy_from_path.as_deref())
            {
                let relative = path.strip_prefix('/').unwrap_or(path);
                if path != "/" {
                    super::operand::validate_relative_path(relative)?;
                }
            }
        }
        entries.push(SvnLogEntry {
            revision,
            author: field("author"),
            date: field("date"),
            message: field("msg"),
            changed_paths,
        });
    }
    Ok(entries)
}

pub fn parse_svn_diff_summarize(xml: &str) -> Result<Vec<SvnDiffEntry>, SvnError> {
    let document =
        roxmltree::Document::parse(xml).map_err(|e| SvnError::XmlParseError(e.to_string()))?;
    if !document.root_element().has_tag_name("diff") {
        return Err(SvnError::XmlParseError("expected SVN diff".into()));
    }
    Ok(document
        .descendants()
        .filter(|n| n.has_tag_name("path"))
        .map(|node| SvnDiffEntry {
            kind: node.attribute("item").unwrap_or("").into(),
            props_changed: node.attribute("props").unwrap_or("none") != "none",
            path: node.text().unwrap_or("").into(),
            item: node.attribute("kind").unwrap_or("").into(),
        })
        .collect())
}

fn extract_tag_content(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let close = format!("</{}>", tag);
    let mut search_from = 0;
    while let Some(rel_pos) = xml[search_from..].find(&open) {
        let start_pos = search_from + rel_pos;
        let after_open = &xml[start_pos + open.len()..];
        // Ensure we matched the tag exactly (next char must be '>' or whitespace for attributes)
        if let Some(ch) = after_open.chars().next() {
            if ch != '>' && !ch.is_ascii_whitespace() {
                // False match (e.g. <urlencoded> when looking for <url>), keep searching
                search_from = start_pos + open.len();
                continue;
            }
        }
        let content_start = after_open.find('>')? + 1;
        let content = &after_open[content_start..];
        let end_pos = content.find(&close)?;
        return Some(xml_unescape(content[..end_pos].trim()));
    }
    None
}

/// Unescape standard XML entities.
fn xml_unescape(s: &str) -> String {
    // Decode exactly once, including numeric references. Chained replacement
    // incorrectly turns the literal filename "&lt;" into "<".
    let wrapped = format!("<value>{s}</value>");
    roxmltree::Document::parse(&wrapped)
        .ok()
        .map(|doc| {
            doc.root_element()
                .children()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect()
        })
        .unwrap_or_else(|| s.to_owned())
}

fn extract_attribute(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let start_pos = xml.find(&open)?;
    let after_tag = &xml[start_pos + open.len()..];
    let tag_end = after_tag.find('>')?;
    extract_attr_from_str(&after_tag[..tag_end], attr)
}

fn extract_attr_from_str(s: &str, attr: &str) -> Option<String> {
    let pattern_dq = format!("{}=\"", attr);
    if let Some(pos) = s.find(&pattern_dq) {
        let after = &s[pos + pattern_dq.len()..];
        let end = after.find('"')?;
        return Some(after[..end].to_string());
    }
    let pattern_sq = format!("{}='", attr);
    if let Some(pos) = s.find(&pattern_sq) {
        let after = &s[pos + pattern_sq.len()..];
        let end = after.find('\'')?;
        return Some(after[..end].to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_svn_info() {
        let xml = r#"<info><entry kind="dir" path="." revision="1234">
<url>https://svn.example.com/repo/trunk</url>
<repository><root>https://svn.example.com/repo</root>
<uuid>a1b2c3d4</uuid></repository>
<commit revision="1234"></commit></entry></info>"#;
        let info = parse_svn_info(xml).unwrap();
        assert_eq!(info.latest_rev, 1234);
    }

    #[test]
    fn test_parse_svn_log() {
        let xml = r#"<log><logentry revision="100"><author>alice</author><date>2025-01-10</date>
<paths><path action="M" kind="file">/trunk/main.rs</path></paths><msg>fix</msg></logentry></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].revision, 100);
    }

    #[test]
    fn test_parse_svn_log_multiple_entries() {
        let xml = r#"<log>
<logentry revision="100"><author>alice</author><date>2025-01-10</date>
<paths><path action="M" kind="file">/trunk/main.rs</path></paths><msg>fix A</msg></logentry>
<logentry revision="101"><author>bob</author><date>2025-01-11</date>
<paths><path action="A" kind="file">/trunk/new.rs</path></paths><msg>add new</msg></logentry>
</log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].revision, 100);
        assert_eq!(entries[0].author, "alice");
        assert_eq!(entries[1].revision, 101);
        assert_eq!(entries[1].author, "bob");
    }

    #[test]
    fn test_parse_svn_log_skips_invalid_revision() {
        let xml = r#"<log>
<logentry><author>alice</author><date>2025-01-10</date><msg>no rev</msg></logentry>
<logentry revision="101"><author>bob</author><date>2025-01-11</date><paths><path action="M">/trunk/a</path></paths><msg>good</msg></logentry>
</log>"#;
        let entries = parse_svn_log(xml).unwrap();
        // Entry without revision should be skipped
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].revision, 101);
    }

    #[test]
    fn test_parse_svn_log_xml_entities() {
        let xml = r#"<log><logentry revision="50"><author>alice</author><date>2025-01-10</date>
<paths><path action="M" kind="file">/trunk/foo &amp; bar.rs</path></paths>
<msg>fix &lt;bug&gt; &amp; improve</msg></logentry></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "fix <bug> & improve");
    }

    #[test]
    fn test_parse_svn_log_empty() {
        let xml = r#"<log></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_parse_svn_log_missing_author() {
        let xml = r#"<log><logentry revision="99"><date>2025-01-10</date>
<paths><path action="M">/trunk/a</path></paths><msg>anonymous commit</msg></logentry></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].author, "");
    }

    #[test]
    fn test_parse_svn_log_copy_from() {
        let xml = r#"<log><logentry revision="200"><author>alice</author><date>2025-01-10</date>
<paths><path action="A" kind="dir" copyfrom-path="/trunk" copyfrom-rev="199">/branches/feature</path></paths>
<msg>branch</msg></logentry></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries[0].changed_paths.len(), 1);
        assert_eq!(
            entries[0].changed_paths[0].copy_from_path.as_deref(),
            Some("/trunk")
        );
        assert_eq!(entries[0].changed_paths[0].copy_from_rev, Some(199));
    }

    #[test]
    fn test_parse_svn_diff_summarize() {
        let xml = r#"<?xml version="1.0"?>
<diff><paths>
<path item="modified" kind="file" props="none">/trunk/src/main.rs</path>
<path item="added" kind="file" props="none">/trunk/src/new.rs</path>
</paths></diff>"#;
        let entries = parse_svn_diff_summarize(xml).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "modified");
        assert_eq!(entries[0].path, "/trunk/src/main.rs");
        assert_eq!(entries[1].kind, "added");
    }

    #[test]
    fn test_parse_svn_diff_summarize_empty() {
        let xml = r#"<?xml version="1.0"?><diff><paths></paths></diff>"#;
        let entries = parse_svn_diff_summarize(xml).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_parse_svn_diff_summarize_props_changed() {
        let xml = r#"<diff><paths>
<path item="none" kind="file" props="modified">/trunk/src/main.rs</path>
</paths></diff>"#;
        let entries = parse_svn_diff_summarize(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].props_changed);
    }

    #[test]
    fn test_xml_unescape() {
        assert_eq!(xml_unescape("foo &amp; bar"), "foo & bar");
        assert_eq!(xml_unescape("a &lt; b &gt; c"), "a < b > c");
        assert_eq!(xml_unescape("&quot;hello&quot;"), "\"hello\"");
        assert_eq!(xml_unescape("it&apos;s"), "it's");
        assert_eq!(xml_unescape("no entities"), "no entities");
    }

    #[test]
    fn test_extract_tag_content_no_prefix_match() {
        // Searching for <url> should NOT match <urlencoded>
        let xml = r#"<urlencoded>wrong</urlencoded><url>right</url>"#;
        let result = extract_tag_content(xml, "url");
        assert_eq!(result, Some("right".to_string()));
    }

    #[test]
    fn test_parse_svn_info_with_entities() {
        let xml = r#"<info><entry kind="dir" path="." revision="5">
<url>https://svn.example.com/repo/trunk</url>
<repository><root>https://svn.example.com/repo</root>
<uuid>a1b2c3d4</uuid></repository>
<commit revision="5"></commit></entry></info>"#;
        let info = parse_svn_info(xml).unwrap();
        assert_eq!(info.url, "https://svn.example.com/repo/trunk");
    }
    #[test]
    fn missing_message_is_incomplete() {
        let xml = r#"<log><logentry revision="7"><paths><path action="A">/a</path></paths></logentry></log>"#;
        let error = parse_svn_log(xml).unwrap_err();
        assert!(!error.is_permanent());
        assert!(error.to_string().contains("msg"));
        assert!(matches!(
            error,
            SvnError::IncompleteLogEntry {
                revision: Some(7),
                missing: "msg",
                paths_seen: 1,
                ..
            }
        ));
    }

    #[test]
    fn malformed_or_missing_paths_is_incomplete() {
        let xml = r#"<log><logentry revision="7"><paths><path"#;
        let error = parse_svn_log(xml).unwrap_err();
        assert!(!error.is_permanent());
        assert!(error.to_string().contains("xml"));
        let xml = r#"<log><logentry revision="7"><paths><path action="A">/a</path></paths><msg></msg></logentry></log>"#;
        assert_eq!(parse_svn_log(xml).unwrap()[0].message, "");
    }
    #[test]
    fn message_without_paths_is_a_complete_empty_revision() {
        // Exactly what `svn log --xml --verbose` prints for an empty revision.
        let xml =
            r#"<log><logentry revision="3"><author>z</author><msg>empty</msg></logentry></log>"#;
        let entries = parse_svn_log(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].revision, entries[0].message.as_str()),
            (3, "empty")
        );
        assert!(entries[0].changed_paths.is_empty());
        let xml = r#"<log><logentry revision="3"><msg/></logentry></log>"#;
        assert!(parse_svn_log(xml).unwrap()[0].changed_paths.is_empty());
    }
    #[test]
    fn interrupted_entry_keeps_only_closed_prefix_and_redacts_excerpt() {
        let xml = format!(
            r#"<log><logentry revision="2"><paths/><msg>ok</msg></logentry><logentry revision="5"><paths><path action="M">/a</path></paths><author>svn+ssh://alice@example.test/a https://user:pass@example.test/b {}</author>"#,
            "書".repeat(2000)
        );
        let err = parse_svn_log(&xml).unwrap_err();
        assert!(!err.is_permanent());
        let SvnError::IncompleteLogEntry {
            revision,
            missing,
            paths_seen,
            raw_excerpt,
            complete_prefix,
        } = err
        else {
            panic!("wrong error")
        };
        assert_eq!((revision, missing, paths_seen), (Some(5), "xml", 1));
        assert_eq!(complete_prefix.len(), 1);
        assert_eq!(complete_prefix[0].revision, 2);
        assert!(raw_excerpt.len() <= 4096 && raw_excerpt.contains("<author>"));
        assert!(!raw_excerpt.contains("alice") && !raw_excerpt.contains("pass"));
    }
}
