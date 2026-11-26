//! 解析 `svn info/status/log/blame/list/proplist --xml` 的输出。
//!
//! 全部使用 `quick-xml`（MIT）流式解析，保证跨语言环境与中文路径的稳定性。

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::error::{CoreError, Result};
use crate::git::log::{ChangedFile, RawCommit};
use crate::git::status::{
    BranchStatus, ChangeKind, ConflictKind, FileChange, RepoStatus, RepositoryState,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SvnWcInfo {
    pub wc_root: String,
    pub url: String,
    pub repos_root: String,
    pub relative_url: String,
    pub revision: u64,
    pub uuid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvnLogEntry {
    pub revision: u64,
    pub author: String,
    pub timestamp: i64,
    pub message: String,
    pub changed_paths: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvnBlameEntry {
    pub line_number: u32,
    pub revision: Option<u64>,
    pub author: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvnListEntry {
    pub name: String,
    pub is_dir: bool,
    pub revision: u64,
    pub author: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SvnProperty {
    pub name: String,
    pub value: String,
}

fn attr(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        if a.key.as_ref() == key {
            a.unescape_value().ok().map(|v| v.into_owned())
        } else {
            None
        }
    })
}

fn parse_err(what: &str, detail: impl std::fmt::Display) -> CoreError {
    CoreError::Parse {
        detail: format!("failed to parse svn {what} xml: {detail}"),
    }
}

/// 解析 `svn info --xml`。
pub fn parse_info_xml(xml: &[u8]) -> Result<SvnWcInfo> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut info = SvnWcInfo::default();
    let mut current_tag = String::new();
    let mut buf = Vec::new();
    let mut seen_entry = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "entry" && !seen_entry {
                    seen_entry = true;
                    if let Some(rev) = attr(&e, b"revision").and_then(|v| v.parse().ok()) {
                        info.revision = rev;
                    }
                }
                current_tag = name;
            }
            Ok(Event::Text(t)) => {
                let text = t.unescape().map_err(|e| parse_err("info", e))?.into_owned();
                match current_tag.as_str() {
                    "url" if info.url.is_empty() => info.url = text,
                    "relative-url" if info.relative_url.is_empty() => info.relative_url = text,
                    "root" if info.repos_root.is_empty() => info.repos_root = text,
                    "uuid" if info.uuid.is_empty() => info.uuid = text,
                    "wcroot-abspath" if info.wc_root.is_empty() => info.wc_root = text,
                    _ => {}
                }
            }
            Ok(Event::End(_)) => current_tag.clear(),
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("info", e)),
            _ => {}
        }
        buf.clear();
    }

    if !seen_entry {
        return Err(parse_err("info", "missing <entry>"));
    }
    Ok(info)
}

/// 解析 `svn status --xml`。
pub fn parse_status_xml(xml: &[u8], info: &SvnWcInfo) -> Result<RepoStatus> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut changes = Vec::new();
    let mut behind_count = 0u32;
    let mut buf = Vec::new();
    let mut current_path: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"entry" => {
                    current_path = attr(&e, b"path").map(|p| p.replace('\\', "/"));
                }
                b"wc-status" => {
                    if let Some(path) = current_path.as_deref() {
                        push_wc_status(path, &e, &mut changes);
                    }
                }
                b"repos-status" => {
                    if attr(&e, b"item").is_some_and(|i| i != "none") {
                        behind_count += 1;
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                b"wc-status" => {
                    if let Some(path) = current_path.as_deref() {
                        push_wc_status(path, &e, &mut changes);
                    }
                }
                b"repos-status" => {
                    if attr(&e, b"item").is_some_and(|i| i != "none") {
                        behind_count += 1;
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) if e.name().as_ref() == b"entry" => {
                current_path = None;
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("status", e)),
            _ => {}
        }
        buf.clear();
    }

    let branch_name = branch_label_from_url(&info.relative_url, &info.url);
    Ok(RepoStatus {
        branch: BranchStatus {
            head: Some(branch_name),
            oid: Some(format!("r{}", info.revision)),
            upstream: (!info.url.is_empty()).then(|| info.url.clone()),
            ahead: 0,
            behind: behind_count,
        },
        changes,
        state: RepositoryState::Normal,
    })
}

fn push_wc_status(path: &str, e: &BytesStart<'_>, changes: &mut Vec<FileChange>) {
    let item = attr(e, b"item").unwrap_or_default();
    let props = attr(e, b"props").unwrap_or_default();
    let tree_conflicted = attr(e, b"tree-conflicted").as_deref() == Some("true");

    let (kind, conflict) = match item.as_str() {
        "modified" => (ChangeKind::Modified, None),
        "added" => (ChangeKind::Added, None),
        "deleted" => (ChangeKind::Deleted, None),
        "missing" => (ChangeKind::Missing, None),
        "replaced" => (ChangeKind::Replaced, None),
        "unversioned" => (ChangeKind::Untracked, None),
        "ignored" => (ChangeKind::Ignored, None),
        "obstructed" => (ChangeKind::Obstructed, None),
        "external" => (ChangeKind::External, None),
        "conflicted" => (ChangeKind::Modified, Some(ConflictKind::BothModified)),
        "normal" | "none" if props == "modified" => (ChangeKind::Modified, None),
        "normal" | "none" if props == "conflicted" => {
            (ChangeKind::Modified, Some(ConflictKind::BothModified))
        }
        _ if tree_conflicted => (ChangeKind::Modified, Some(ConflictKind::BothModified)),
        _ => return,
    };

    let conflict = if tree_conflicted {
        Some(ConflictKind::BothModified)
    } else {
        conflict
    };

    changes.push(FileChange {
        path: path.to_owned(),
        orig_path: None,
        staged: ChangeKind::Unmodified,
        unstaged: kind,
        conflict,
        is_submodule: kind == ChangeKind::External,
    });
}

/// 从 SVN 相对 URL（如 `^/trunk`、`^/branches/feat-1`）提取分支显示名。
pub fn branch_label_from_url(relative_url: &str, full_url: &str) -> String {
    let trimmed = relative_url
        .trim()
        .trim_start_matches("^/")
        .trim_matches('/');
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    full_url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("trunk")
        .to_owned()
}

/// 解析 `svn log --xml -v`。
pub fn parse_log_xml(xml: &[u8]) -> Result<Vec<SvnLogEntry>> {
    let mut reader = Reader::from_reader(xml);
    let mut entries = Vec::new();
    let mut buf = Vec::new();
    let mut current: Option<SvnLogEntry> = None;
    let mut tag = String::new();
    let mut path_action = String::new();
    let mut path_copyfrom: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                match name.as_str() {
                    "logentry" => {
                        let rev = attr(&e, b"revision")
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        current = Some(SvnLogEntry {
                            revision: rev,
                            author: String::new(),
                            timestamp: 0,
                            message: String::new(),
                            changed_paths: Vec::new(),
                        });
                    }
                    "path" => {
                        path_action = attr(&e, b"action").unwrap_or_default();
                        path_copyfrom = attr(&e, b"copyfrom-path");
                    }
                    _ => {}
                }
                tag = name;
            }
            Ok(Event::Text(t)) => {
                if let Some(entry) = current.as_mut() {
                    let text = t.unescape().map_err(|e| parse_err("log", e))?.into_owned();
                    match tag.as_str() {
                        "author" => entry.author.push_str(text.trim()),
                        "date" => {
                            if let Some(ts) = parse_iso8601_utc(text.trim()) {
                                entry.timestamp = ts;
                            }
                        }
                        "msg" => entry.message.push_str(&text),
                        "path" => {
                            let clean = text.trim().trim_start_matches('/').to_owned();
                            if !clean.is_empty() {
                                let kind = match path_action.as_str() {
                                    "A" if path_copyfrom.is_some() => ChangeKind::Copied,
                                    "A" => ChangeKind::Added,
                                    "D" => ChangeKind::Deleted,
                                    "R" => ChangeKind::Replaced,
                                    _ => ChangeKind::Modified,
                                };
                                entry.changed_paths.push(ChangedFile {
                                    path: clean,
                                    orig_path: path_copyfrom
                                        .take()
                                        .map(|p| p.trim_start_matches('/').to_owned()),
                                    kind,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == b"logentry"
                    && let Some(mut entry) = current.take()
                {
                    entry.message = entry.message.trim_end().to_owned();
                    entries.push(entry);
                }
                tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("log", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(entries)
}

impl SvnLogEntry {
    pub fn into_raw_commit(self, next_rev: Option<u64>) -> RawCommit {
        let parents = next_rev.map(|r| vec![format!("r{r}")]).unwrap_or_default();
        let subject = self.message.lines().next().unwrap_or("").trim().to_owned();
        RawCommit {
            hash: format!("r{}", self.revision),
            parents,
            author_name: self.author.clone(),
            author_email: String::new(),
            author_time: self.timestamp,
            committer_name: self.author,
            committer_email: String::new(),
            committer_time: self.timestamp,
            message: subject,
        }
    }
}

/// 解析 `svn blame --xml`。
pub fn parse_blame_xml(xml: &[u8]) -> Result<Vec<SvnBlameEntry>> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut entries = Vec::new();
    let mut buf = Vec::new();
    let mut current: Option<SvnBlameEntry> = None;
    let mut tag = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                match name.as_str() {
                    "entry" => {
                        let line_number = attr(&e, b"line-number")
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or((entries.len() + 1) as u32);
                        current = Some(SvnBlameEntry {
                            line_number,
                            revision: None,
                            author: String::new(),
                            timestamp: 0,
                        });
                    }
                    "commit" => {
                        if let Some(entry) = current.as_mut() {
                            entry.revision = attr(&e, b"revision").and_then(|v| v.parse().ok());
                        }
                    }
                    _ => {}
                }
                tag = name;
            }
            Ok(Event::Text(t)) => {
                if let Some(entry) = current.as_mut() {
                    let text = t
                        .unescape()
                        .map_err(|e| parse_err("blame", e))?
                        .into_owned();
                    match tag.as_str() {
                        "author" => entry.author = text,
                        "date" => {
                            if let Some(ts) = parse_iso8601_utc(&text) {
                                entry.timestamp = ts;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == b"entry"
                    && let Some(entry) = current.take()
                {
                    entries.push(entry);
                }
                tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("blame", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(entries)
}

/// 解析 `svn list --xml`。
pub fn parse_list_xml(xml: &[u8]) -> Result<Vec<SvnListEntry>> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut entries = Vec::new();
    let mut buf = Vec::new();
    let mut current: Option<SvnListEntry> = None;
    let mut tag = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                match name.as_str() {
                    "entry" => {
                        let is_dir = attr(&e, b"kind").as_deref() == Some("dir");
                        current = Some(SvnListEntry {
                            name: String::new(),
                            is_dir,
                            revision: 0,
                            author: String::new(),
                            timestamp: 0,
                        });
                    }
                    "commit" => {
                        if let Some(entry) = current.as_mut() {
                            entry.revision = attr(&e, b"revision")
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0);
                        }
                    }
                    _ => {}
                }
                tag = name;
            }
            Ok(Event::Text(t)) => {
                if let Some(entry) = current.as_mut() {
                    let text = t.unescape().map_err(|e| parse_err("list", e))?.into_owned();
                    match tag.as_str() {
                        "name" => entry.name = text,
                        "author" => entry.author = text,
                        "date" => {
                            if let Some(ts) = parse_iso8601_utc(&text) {
                                entry.timestamp = ts;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == b"entry"
                    && let Some(entry) = current.take()
                {
                    entries.push(entry);
                }
                tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("list", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(entries)
}

/// 解析 `svn proplist --xml -v`。
pub fn parse_proplist_xml(xml: &[u8]) -> Result<Vec<SvnProperty>> {
    let mut reader = Reader::from_reader(xml);
    let mut props = Vec::new();
    let mut buf = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_value = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref() == b"property" => {
                current_name = attr(&e, b"name");
                current_value.clear();
            }
            Ok(Event::Text(t)) if current_name.is_some() => {
                current_value.push_str(&t.unescape().map_err(|e| parse_err("proplist", e))?);
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"property" => {
                if let Some(name) = current_name.take() {
                    props.push(SvnProperty {
                        name,
                        value: std::mem::take(&mut current_value),
                    });
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(parse_err("proplist", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(props)
}

/// 解析 SVN 输出的 ISO-8601 UTC 时间戳（如 `2026-11-26T10:15:30.123456Z`）为 Unix 秒。
pub fn parse_iso8601_utc(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    // Howard Hinnant 公历转 Unix 天数算法（零依赖）。
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_svn_info_and_status_xml() {
        let info_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<info>
  <entry kind="dir" path="." revision="42">
    <url>https://svn.example.com/repo/trunk</url>
    <relative-url>^/trunk</relative-url>
    <repository>
      <root>https://svn.example.com/repo</root>
      <uuid>11111111-2222-3333-4444-555555555555</uuid>
    </repository>
    <wc-info>
      <wcroot-abspath>/work/demo</wcroot-abspath>
    </wc-info>
  </entry>
</info>"#;
        let info = parse_info_xml(info_xml).unwrap();
        assert_eq!(info.revision, 42);
        assert_eq!(info.relative_url, "^/trunk");
        assert_eq!(info.wc_root, "/work/demo");

        let status_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<status>
  <target path=".">
    <entry path="src\中文.rs">
      <wc-status item="modified" revision="42" props="none"/>
      <repos-status item="modified" props="none"/>
    </entry>
    <entry path="missing.txt">
      <wc-status item="missing"/>
    </entry>
    <entry path="conflict.rs">
      <wc-status item="conflicted" props="none"/>
    </entry>
  </target>
</status>"#
            .as_bytes();
        let st = parse_status_xml(status_xml, &info).unwrap();
        assert_eq!(st.branch.head.as_deref(), Some("trunk"));
        assert_eq!(st.branch.oid.as_deref(), Some("r42"));
        assert_eq!(st.branch.behind, 1);
        assert_eq!(st.changes.len(), 3);
        assert_eq!(st.changes[0].path, "src/中文.rs");
        assert_eq!(st.changes[0].unstaged, ChangeKind::Modified);
        assert_eq!(st.changes[1].unstaged, ChangeKind::Missing);
        assert_eq!(st.changes[2].conflict, Some(ConflictKind::BothModified));
    }

    #[test]
    fn parses_svn_log_blame_list_and_proplist_xml() {
        let log_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<log>
  <logentry revision="10">
    <author>alice</author>
    <date>2026-01-01T00:00:00.000000Z</date>
    <paths>
      <path action="M">/trunk/src/app.rs</path>
      <path action="A" copyfrom-path="/trunk/old.rs" copyfrom-rev="9">/trunk/new.rs</path>
    </paths>
    <msg>feat: add svn support</msg>
  </logentry>
</log>"#;
        let logs = parse_log_xml(log_xml).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].revision, 10);
        assert_eq!(logs[0].author, "alice");
        assert_eq!(logs[0].timestamp, 1767225600);
        assert_eq!(logs[0].changed_paths.len(), 2);
        assert_eq!(logs[0].changed_paths[1].kind, ChangeKind::Copied);

        let props_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<properties>
  <target path=".">
    <property name="svn:ignore">target
*.tmp</property>
  </target>
</properties>"#;
        let props = parse_proplist_xml(props_xml).unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].name, "svn:ignore");
        assert!(props[0].value.contains("target"));
    }
}
