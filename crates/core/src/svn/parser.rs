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

pub fn parse_svn_info(xml: &str) -> Result<SvnInfo, SvnError> {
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

pub fn parse_svn_log(xml: &str) -> Result<Vec<SvnLogEntry>, SvnError> {
    debug!("parsing svn log XML ({} bytes)", xml.len());
    let mut entries = Vec::new();
    let parts: Vec<&str> = xml.split("<logentry").collect();
    for part in parts.iter().skip(1) {
        let entry_xml = match part.find("</logentry>") {
            Some(pos) => &part[..pos],
            None => part,
        };
        let revision = match extract_attribute_from_fragment(entry_xml, "revision")
            .and_then(|s| s.parse::<i64>().ok())
        {
            Some(rev) => rev,
            None => {
                warn!("skipping SVN log entry with missing or unparseable revision attribute");
                continue;
            }
        };
        let author = extract_tag_content(entry_xml, "author").unwrap_or_default();
        let date = extract_tag_content(entry_xml, "date").unwrap_or_default();
        let message = extract_tag_content(entry_xml, "msg").unwrap_or_default();
        let changed_paths = parse_changed_paths(entry_xml);
        entries.push(SvnLogEntry {
            revision,
            author,
            date,
            message,
            changed_paths,
        });
    }
    debug!(count = entries.len(), "parsed svn log entries");
    Ok(entries)
}

pub fn parse_svn_diff_summarize(xml: &str) -> Result<Vec<SvnDiffEntry>, SvnError> {
    debug!("parsing svn diff --summarize XML ({} bytes)", xml.len());
    let mut entries = Vec::new();
    let parts: Vec<&str> = xml.split("<path ").collect();
    for part in parts.iter().skip(1) {
        let fragment = match part.find("</path>") {
            Some(pos) => &part[..pos],
            None => continue,
        };
        let item = extract_attribute_from_fragment(fragment, "item").unwrap_or_default();
        let kind_attr = extract_attribute_from_fragment(fragment, "kind").unwrap_or_default();
        let props = extract_attribute_from_fragment(fragment, "props").unwrap_or_default();
        let path = match fragment.find('>') {
            Some(pos) => fragment[pos + 1..].trim().to_string(),
            None => String::new(),
        };
        entries.push(SvnDiffEntry {
            kind: item,
            props_changed: props != "none",
            path,
            item: kind_attr,
        });
    }
    debug!(count = entries.len(), "parsed svn diff entries");
    Ok(entries)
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
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn extract_attribute(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let start_pos = xml.find(&open)?;
    let after_tag = &xml[start_pos + open.len()..];
    let tag_end = after_tag.find('>')?;
    extract_attr_from_str(&after_tag[..tag_end], attr)
}

fn extract_attribute_from_fragment(fragment: &str, attr: &str) -> Option<String> {
    extract_attr_from_str(fragment, attr)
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

fn parse_changed_paths(entry_xml: &str) -> Vec<SvnChangedPath> {
    let mut paths = Vec::new();
    let paths_block = match entry_xml.find("<paths>") {
        Some(start) => {
            let rest = &entry_xml[start..];
            match rest.find("</paths>") {
                Some(end) => &rest[..end],
                None => return paths,
            }
        }
        None => return paths,
    };
    let parts: Vec<&str> = paths_block.split("<path").collect();
    for part in parts.iter().skip(1) {
        let fragment = match part.find("</path>") {
            Some(pos) => &part[..pos],
            None => continue,
        };
        let action = extract_attribute_from_fragment(fragment, "action").unwrap_or_default();
        let copy_from_path = extract_attribute_from_fragment(fragment, "copyfrom-path");
        let copy_from_rev = extract_attribute_from_fragment(fragment, "copyfrom-rev")
            .and_then(|s| s.parse::<i64>().ok());
        let path = match fragment.find('>') {
            Some(pos) => fragment[pos + 1..].trim().to_string(),
            None => String::new(),
        };
        paths.push(SvnChangedPath {
            action,
            path,
            copy_from_path,
            copy_from_rev,
        });
    }
    paths
}

/// The generic log parser also reads non-verbose output. Team sync needs a
/// stricter boundary: consume the entire fixed "svn log --xml --verbose"
/// grammar before giving the engine even one revision.
#[derive(Debug, Clone, Copy)]
pub(super) struct LogFault {
    pub revision: Option<i64>,
    pub missing: &'static str,
    pub paths: usize,
}

pub(super) fn parse_verbose_log(xml: &str) -> Result<Vec<SvnLogEntry>, LogFault> {
    let mut entries = Vec::new();
    parse_verbose_log_into(xml, &mut entries).map(|()| entries)
}

/// As [`parse_verbose_log`], but on a fault `entries` keeps every entry that
/// closed before it, so one exact re-read can repair only the faulting one.
pub(super) fn parse_verbose_log_into(
    xml: &str,
    entries: &mut Vec<SvnLogEntry>,
) -> Result<(), LogFault> {
    let mut fault = LogFault {
        revision: None,
        missing: "parse error",
        paths: 0,
    };
    let mut input = xml.trim();
    if input.starts_with("<?xml ") {
        input = input.split_once("?>").ok_or(fault)?.1.trim_start();
    }
    input = input.strip_prefix("<log>").ok_or(fault)?.trim_start();
    while !input.starts_with("</log>") {
        let (header, rest) = input
            .strip_prefix("<logentry")
            .and_then(|s| s.split_once('>'))
            .ok_or(fault)?;
        let attrs = log_attributes(header).ok_or(fault)?;
        let revision = attrs
            .get("revision")
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|n| *n > 0)
            .ok_or(fault)?;
        fault.revision = Some(revision);
        fault.paths = 0;
        input = rest.trim_start();
        let mut field = |name: &str| -> Result<Option<String>, LogFault> {
            if let Some(rest) = input.strip_prefix(&format!("<{name}/>")) {
                input = rest.trim_start();
                return Ok(Some(String::new()));
            }
            let Some(rest) = input.strip_prefix(&format!("<{name}>")) else {
                return Ok(None);
            };
            let (content, tail) = rest.split_once(&format!("</{name}>")).ok_or(fault)?;
            input = tail.trim_start();
            Ok(Some(log_text(content).ok_or(fault)?))
        };
        let author = field("author")?.unwrap_or_default();
        let date = field("date")?.unwrap_or_default();
        let mut changed_paths = Vec::new();
        if let Some(rest) = input.strip_prefix("<paths/>") {
            input = rest.trim_start();
        } else if let Some(rest) = input.strip_prefix("<paths>") {
            // No <paths> at all is a real empty revision (svndumpfilter,
            // svnsync): SVN omits it when nothing changed. A partial authz
            // read drops <msg> instead, which is still refused below.
            input = rest.trim_start();
            while !input.starts_with("</paths>") {
                let (header, rest) = input
                    .strip_prefix("<path")
                    .and_then(|s| s.split_once('>'))
                    .ok_or(fault)?;
                let attrs = log_attributes(header).ok_or(fault)?;
                let (path, rest) = rest.split_once("</path>").ok_or(fault)?;
                let action = attrs
                    .get("action")
                    .filter(|s| matches!(s.as_str(), "A" | "D" | "M" | "R"))
                    .ok_or(fault)?;
                let path = log_text(path).filter(|s| s.starts_with('/')).ok_or(fault)?;
                changed_paths.push(SvnChangedPath {
                    action: action.clone(),
                    path,
                    copy_from_path: attrs.get("copyfrom-path").cloned(),
                    copy_from_rev: attrs
                        .get("copyfrom-rev")
                        .map(|s| s.parse().map_err(|_| fault))
                        .transpose()?,
                });
                fault.paths += 1;
                input = rest.trim_start();
            }
            input = input["</paths>".len()..].trim_start();
        }
        let message = if let Some(rest) = input.strip_prefix("<msg/>") {
            input = rest.trim_start();
            String::new()
        } else {
            let rest = input.strip_prefix("<msg>").ok_or(LogFault {
                missing: "msg",
                ..fault
            })?;
            let (message, rest) = rest.split_once("</msg>").ok_or(fault)?;
            input = rest.trim_start();
            log_text(message).ok_or(fault)?
        };
        input = input.strip_prefix("</logentry>").ok_or(fault)?.trim_start();
        entries.push(SvnLogEntry {
            revision,
            author,
            date,
            message,
            changed_paths,
        });
    }
    if input != "</log>" {
        return Err(fault);
    }
    Ok(())
}

fn log_attributes(mut input: &str) -> Option<std::collections::HashMap<&str, String>> {
    let mut attrs = std::collections::HashMap::new();
    while !input.trim().is_empty() {
        if !input.starts_with(char::is_whitespace) {
            return None;
        }
        let (name, rest) = input.trim_start().split_once('=')?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') {
            return None;
        }
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, tail) = rest[1..].split_once(quote)?;
        if attrs.insert(name, log_text(value)?).is_some() {
            return None;
        }
        input = tail;
    }
    Some(attrs)
}

// Decode each reference just once. Unknown entities, nested markup or a
// cut-off reference in an otherwise closed document must not become data.
fn log_text(mut s: &str) -> Option<String> {
    if s.contains('<') || s.contains("]]>") {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    while let Some((head, tail)) = s.split_once('&') {
        out.push_str(head);
        let (reference, rest) = tail.split_once(';')?;
        out.push(match reference {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ if reference.starts_with("#x") => {
                char::from_u32(u32::from_str_radix(&reference[2..], 16).ok()?)?
            }
            _ => char::from_u32(reference.strip_prefix('#')?.parse().ok()?)?,
        });
        s = rest;
    }
    out.push_str(s);
    (!out.chars().any(
        |c| matches!(c,'\0'..='\u{8}'|'\u{b}'|'\u{c}'|'\u{e}'..='\u{1f}'|'\u{fffe}'|'\u{ffff}'),
    ))
    .then_some(out)
}

#[cfg(test)]
mod verbose_tests {
    use super::*;
    #[test]
    fn message_without_paths_is_a_complete_empty_revision() {
        // Exactly what `svn log --xml --verbose` prints for an empty revision.
        let xml =
            r#"<log><logentry revision="3"><author>z</author><msg>empty</msg></logentry></log>"#;
        let entries = parse_verbose_log(xml).unwrap();
        assert_eq!(
            (entries[0].revision, entries[0].message.as_str()),
            (3, "empty")
        );
        assert!(entries[0].changed_paths.is_empty());
        // A wholly unreadable revision has neither, and is still refused.
        let err =
            parse_verbose_log(r#"<log><logentry revision="3"></logentry></log>"#).unwrap_err();
        assert_eq!((err.missing, err.revision), ("msg", Some(3)));
    }
    #[test]
    fn a_fault_keeps_only_entries_that_closed_before_it() {
        let xml = r#"<log><logentry revision="2"><msg>a</msg></logentry><logentry revision="3"><paths><path action="A">/b</path></paths></logentry></log>"#;
        let mut entries = Vec::new();
        let err = parse_verbose_log_into(xml, &mut entries).unwrap_err();
        assert_eq!((err.missing, err.revision, err.paths), ("msg", Some(3), 1));
        assert_eq!(entries.iter().map(|e| e.revision).collect::<Vec<_>>(), [2]);
    }
    #[test]
    fn strict_team_xml_rejects_partial_entries_not_empty_messages() {
        let xml = r#"<log><logentry revision="2"><author>test</author><paths><path action="A">/a</path></paths><msg></msg></logentry></log>"#;
        assert_eq!(parse_verbose_log(xml).unwrap()[0].message, "");
        for (broken, reason) in [
            (xml.replace("<msg></msg>", ""), "msg"),
            (xml.replace("</log>", ""), "parse error"),
            (xml.replace("</path>", "</other>"), "parse error"),
            (xml.replace("/a", "/a&bad;"), "parse error"),
            (xml.replace("</msg>", ""), "parse error"),
        ] {
            let err = parse_verbose_log(&broken).unwrap_err();
            assert_eq!(err.missing, reason);
            assert_eq!(err.revision, Some(2));
        }
    }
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
<logentry revision="101"><author>bob</author><date>2025-01-11</date><msg>good</msg></logentry>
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
<msg>anonymous commit</msg></logentry></log>"#;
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
}
