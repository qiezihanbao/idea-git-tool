//! SVN 读写操作与工作副本管理。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::blame::{BlameCommit, BlameResult, FileRevision};
use crate::commit::{CommitOptions, CommitResult};
use crate::error::{CoreError, Result};
use crate::git::branches::{BranchKind, BranchRef};
use crate::git::status::{ChangeKind, RepoStatus};
use crate::graph::GraphLayouter;
use crate::history::{CommitDetails, LogCommit, LogFilter, LogPage};
use crate::repo::{Repository, VcsKind};
use crate::svn::runner::SvnExecutable;
use crate::svn::xml::{self, SvnProperty, SvnWcInfo, branch_label_from_url};
use crate::tags::TagInfo;

#[derive(Debug, Clone)]
pub struct SvnBackend {
    pub(crate) svn: SvnExecutable,
    pub(crate) root: PathBuf,
    pub(crate) info: SvnWcInfo,
}

impl SvnBackend {
    pub fn open(svn: SvnExecutable, path: &Path) -> Result<Self> {
        let out = svn.run(path, ["info", "--xml"])?;
        let info = xml::parse_info_xml(&out.stdout)?;
        let root = if !info.wc_root.is_empty() {
            PathBuf::from(&info.wc_root)
        } else {
            path.to_path_buf()
        };
        Ok(Self { svn, root, info })
    }

    fn refresh_info(&self) -> Result<SvnWcInfo> {
        let out = self.svn.run(&self.root, ["info", "--xml"])?;
        xml::parse_info_xml(&out.stdout)
    }

    pub fn status(&self) -> Result<RepoStatus> {
        let info = self.refresh_info().unwrap_or_else(|_| self.info.clone());
        let out = self.svn.run(&self.root, ["status", "--xml"])?;
        xml::parse_status_xml(&out.stdout, &info)
    }

    /// 联网检查远程更新（`svn status -u --xml`），用于后台定时检查或手动刷新。
    pub fn check_remote_status(&self) -> Result<RepoStatus> {
        let info = self.refresh_info().unwrap_or_else(|_| self.info.clone());
        let out = self.svn.run(&self.root, ["status", "-u", "--xml"])?;
        xml::parse_status_xml(&out.stdout, &info)
    }

    /// 列出 SVN 的 `trunk` 与 `branches/*` 目录作为分支列表。
    pub fn branches(&self) -> Result<Vec<BranchRef>> {
        let info = self.refresh_info().unwrap_or_else(|_| self.info.clone());
        let current_label = branch_label_from_url(&info.relative_url, &info.url);
        let mut refs = Vec::new();
        refs.push(BranchRef {
            name: "trunk".into(),
            full_ref: "^/trunk".into(),
            kind: BranchKind::Remote,
            remote: Some("svn".into()),
            target: format!("r{}", info.revision),
            is_current: current_label == "trunk",
            upstream: Some(format!("{}/trunk", info.repos_root.trim_end_matches('/'))),
            ahead: 0,
            behind: 0,
            upstream_gone: false,
            committer_time: 0,
            subject: String::new(),
        });

        let branches_url = format!("{}/branches", info.repos_root.trim_end_matches('/'));
        if let Ok(out) = self.svn.run(&self.root, ["list", "--xml", &branches_url])
            && let Ok(entries) = xml::parse_list_xml(&out.stdout)
        {
            for entry in entries.into_iter().filter(|e| e.is_dir) {
                let name = format!("branches/{}", entry.name);
                refs.push(BranchRef {
                    is_current: current_label == name,
                    full_ref: format!("^/{name}"),
                    upstream: Some(format!("{branches_url}/{}", entry.name)),
                    name,
                    kind: BranchKind::Remote,
                    remote: Some("svn".into()),
                    target: format!("r{}", entry.revision),
                    ahead: 0,
                    behind: 0,
                    upstream_gone: false,
                    committer_time: entry.timestamp,
                    subject: String::new(),
                });
            }
        }
        Ok(refs)
    }

    /// 列出 `^/tags/*` 目录作为标签列表。
    pub fn tags(&self) -> Result<Vec<TagInfo>> {
        let tags_url = format!("{}/tags", self.info.repos_root.trim_end_matches('/'));
        let Ok(out) = self.svn.run(&self.root, ["list", "--xml", &tags_url]) else {
            return Ok(Vec::new());
        };
        let entries = xml::parse_list_xml(&out.stdout)?;
        Ok(entries
            .into_iter()
            .filter(|e| e.is_dir)
            .map(|e| TagInfo {
                name: e.name,
                target: format!("r{}", e.revision),
                annotated: false,
                message: None,
            })
            .collect())
    }

    pub fn log(&self, filter: &LogFilter) -> Result<LogPage> {
        let max_count = if filter.max_count == 0 {
            200
        } else {
            filter.max_count
        };
        let mut args: Vec<String> = vec![
            "log".into(),
            "--xml".into(),
            "-l".into(),
            (max_count + 1).to_string(),
        ];
        if let Some(text) = filter.text.as_deref().filter(|t| !t.trim().is_empty()) {
            args.push("--search".into());
            args.push(text.to_owned());
        }
        for author in &filter.authors {
            args.push("--search".into());
            args.push(author.clone());
        }
        if !filter.paths.is_empty() {
            args.extend(filter.paths.iter().cloned());
        }
        let out = self.svn.run(&self.root, &args)?;
        let mut entries = xml::parse_log_xml(&out.stdout)?;
        let has_more = entries.len() > max_count as usize;
        entries.truncate(max_count as usize);

        let revisions: Vec<u64> = entries.iter().map(|e| e.revision).collect();
        let mut layouter = GraphLayouter::with_capacity(entries.len());
        let mut commits = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.into_iter().enumerate() {
            let next_rev = revisions.get(idx + 1).copied();
            let raw = entry.into_raw_commit(next_rev);
            let graph = layouter.push(&raw.hash, &raw.parents);
            commits.push(LogCommit {
                hash: raw.hash,
                parents: raw.parents,
                subject: raw.message,
                author_name: raw.author_name,
                author_email: raw.author_email,
                author_time: raw.author_time,
                committer_name: raw.committer_name,
                committer_email: raw.committer_email,
                committer_time: raw.committer_time,
                refs: Vec::new(),
                graph,
            });
        }
        Ok(LogPage { commits, has_more })
    }

    pub fn commit_details(&self, rev_str: &str) -> Result<CommitDetails> {
        let rev = parse_rev_number(rev_str)?;
        let rev_arg = rev.to_string();
        let out = self
            .svn
            .run(&self.root, ["log", "--xml", "-v", "-r", &rev_arg])?;
        let entry = xml::parse_log_xml(&out.stdout)?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Parse {
                detail: format!("no svn log entry for r{rev}"),
            })?;
        Ok(CommitDetails {
            hash: format!("r{}", entry.revision),
            parents: (entry.revision > 1)
                .then(|| vec![format!("r{}", entry.revision - 1)])
                .unwrap_or_default(),
            message: entry.message,
            author_name: entry.author.clone(),
            author_email: String::new(),
            author_time: entry.timestamp,
            committer_name: entry.author,
            committer_email: String::new(),
            committer_time: entry.timestamp,
            files: entry.changed_paths,
        })
    }

    /// 读取指定修订版本的文件内容；`HEAD` 或 `BASE` 映射到离线可用的 `BASE`（pristine）。
    pub fn file_at_revision(&self, rev: &str, path: &str) -> Result<String> {
        let r = match rev {
            "HEAD" | "BASE" | "" => "BASE".to_owned(),
            other => parse_rev_number(other)?.to_string(),
        };
        let out = self.svn.run(&self.root, ["cat", "-r", &r, path])?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn blame(&self, path: &str) -> Result<BlameResult> {
        let out = self.svn.run(&self.root, ["blame", "--xml", path])?;
        let entries = xml::parse_blame_xml(&out.stdout)?;
        let mut commits: Vec<BlameCommit> = Vec::new();
        let mut index_by_hash: HashMap<String, u32> = HashMap::new();
        let mut lines = Vec::with_capacity(entries.len());
        for e in entries {
            let (hash, uncommitted) = match e.revision {
                Some(rev) => (format!("r{rev}"), false),
                None => ("00000000".to_owned(), true),
            };
            let idx = *index_by_hash.entry(hash.clone()).or_insert_with(|| {
                let i = commits.len() as u32;
                commits.push(BlameCommit {
                    hash: hash.clone(),
                    author_name: e.author,
                    author_email: String::new(),
                    author_time: e.timestamp,
                    summary: if uncommitted {
                        String::new()
                    } else {
                        format!("Revision {hash}")
                    },
                    is_uncommitted: uncommitted,
                });
                i
            });
            lines.push(idx);
        }
        Ok(BlameResult { commits, lines })
    }

    pub fn file_history(&self, path: &str, max_count: u32) -> Result<Vec<FileRevision>> {
        let limit = if max_count == 0 { 500 } else { max_count }.to_string();
        let out = self
            .svn
            .run(&self.root, ["log", "--xml", "-l", &limit, path])?;
        let entries = xml::parse_log_xml(&out.stdout)?;
        let revisions: Vec<u64> = entries.iter().map(|e| e.revision).collect();
        Ok(entries
            .into_iter()
            .enumerate()
            .map(|(i, e)| FileRevision {
                hash: format!("r{}", e.revision),
                parents: revisions
                    .get(i + 1)
                    .map(|r| vec![format!("r{r}")])
                    .unwrap_or_default(),
                author_name: e.author,
                author_email: String::new(),
                author_time: e.timestamp,
                subject: e.message.lines().next().unwrap_or("").trim().to_owned(),
                path: path.to_owned(),
                orig_path: None,
                kind: ChangeKind::Modified,
            })
            .collect())
    }

    /// SVN 提交：支持按块/按行部分提交（事务式备份原工作文件 → 写入部分内容 → commit → 还原原文件）。
    pub fn commit(&self, options: &CommitOptions) -> Result<CommitResult> {
        let message = options.message.trim();
        if message.is_empty() {
            return Err(CoreError::EmptyCommitMessage);
        }
        if options.amend {
            return Err(CoreError::Unsupported {
                operation: "amend".into(),
            });
        }
        if options.paths.is_empty() && options.partial.is_empty() {
            return Err(CoreError::NothingToCommit);
        }

        // 1. 备份并写入需要部分提交的文件（无论提交成功或失败都保证还原）。
        let mut backups: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        for partial in &options.partial {
            let full = self.root.join(&partial.path);
            let original = std::fs::read(&full)?;
            backups.push((full.clone(), original));
            std::fs::write(&full, partial.content.as_bytes())?;
        }

        let commit_res = (|| -> Result<CommitResult> {
            let mut msg_file = tempfile::NamedTempFile::new()?;
            std::io::Write::write_all(&mut msg_file, message.as_bytes())?;

            let mut target_paths: Vec<String> = options.paths.clone();
            for p in &options.partial {
                if !target_paths.contains(&p.path) {
                    target_paths.push(p.path.clone());
                }
            }
            let file_count = target_paths.len() as u32;
            let mut targets_file = tempfile::NamedTempFile::new()?;
            for p in &target_paths {
                std::io::Write::write_all(&mut targets_file, p.as_bytes())?;
                std::io::Write::write_all(&mut targets_file, b"\n")?;
            }

            let out = self.svn.run(
                &self.root,
                [
                    "commit",
                    "-F",
                    &msg_file.path().to_string_lossy(),
                    "--targets",
                    &targets_file.path().to_string_lossy(),
                ],
            )?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let rev = stdout
                .lines()
                .rev()
                .find_map(|line| {
                    line.trim()
                        .strip_prefix("Committed revision ")
                        .and_then(|s| s.trim_end_matches('.').parse::<u64>().ok())
                })
                .map(|r| format!("r{r}"))
                .unwrap_or_else(|| "HEAD".into());
            Ok(CommitResult {
                hash: rev,
                subject: message.lines().next().unwrap_or("").to_owned(),
                file_count,
            })
        })();

        // 2. 还原部分提交文件的原始工作区内容。
        for (path, original) in backups {
            let _ = std::fs::write(path, original);
        }
        commit_res
    }

    pub fn revert(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec!["revert", "-R", "--"];
        args.extend(paths.iter().map(String::as_str));
        self.svn.run(&self.root, args)?;
        Ok(())
    }

    pub fn add_paths(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec!["add", "--force", "--"];
        args.extend(paths.iter().map(String::as_str));
        self.svn.run(&self.root, args)?;
        Ok(())
    }

    pub fn update(&self) -> Result<String> {
        let out = self
            .svn
            .run(&self.root, ["update", "--accept", "postpone"])?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    pub fn switch(&self, target: &str) -> Result<()> {
        self.svn.run(&self.root, ["switch", target])?;
        Ok(())
    }

    pub fn copy_branch_or_tag(&self, target_url: &str, message: &str) -> Result<()> {
        self.svn.run(
            &self.root,
            ["copy", &self.info.url, target_url, "-m", message],
        )?;
        Ok(())
    }

    pub fn merge(&self, source_url: &str) -> Result<()> {
        self.svn
            .run(&self.root, ["merge", "--accept", "postpone", source_url])?;
        Ok(())
    }

    pub fn resolve(&self, path: &str, accept: &str) -> Result<()> {
        self.svn
            .run(&self.root, ["resolve", "--accept", accept, "--", path])?;
        Ok(())
    }

    /// 读取 SVN 文本冲突的三方版本：`.rOLD`（base）、`.mine`（ours）、`.rNEW`（theirs）。
    pub fn conflict_versions(
        &self,
        path: &str,
    ) -> Result<(Option<String>, Option<String>, Option<String>)> {
        let target = self.root.join(path);
        let Some(parent) = target.parent() else {
            return Ok((None, None, None));
        };
        let Some(file_name) = target.file_name().and_then(|n| n.to_str()) else {
            return Ok((None, None, None));
        };
        let mine_path = parent.join(format!("{file_name}.mine"));
        let ours = std::fs::read_to_string(&mine_path).ok();

        let prefix = format!("{file_name}.r");
        let mut rev_files: Vec<(u64, PathBuf)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some(rest) = name.strip_prefix(&prefix)
                    && let Ok(rev) = rest.parse::<u64>()
                {
                    rev_files.push((rev, entry.path()));
                }
            }
        }
        rev_files.sort_by_key(|(rev, _)| *rev);
        let base = rev_files
            .first()
            .and_then(|(_, p)| std::fs::read_to_string(p).ok())
            .or_else(|| self.file_at_revision("BASE", path).ok());
        let theirs = (rev_files.len() >= 2)
            .then(|| {
                rev_files
                    .last()
                    .and_then(|(_, p)| std::fs::read_to_string(p).ok())
            })
            .flatten();
        Ok((base, ours, theirs))
    }

    pub fn delete_force(&self, path: &str) -> Result<()> {
        self.svn
            .run(&self.root, ["delete", "--force", "--", path])?;
        Ok(())
    }

    pub fn lock(&self, paths: &[String], message: Option<&str>, steal: bool) -> Result<()> {
        let mut args: Vec<String> = vec!["lock".into()];
        if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
            args.push("-m".into());
            args.push(m.to_owned());
        }
        if steal {
            args.push("--force".into());
        }
        args.push("--".into());
        args.extend(paths.iter().cloned());
        self.svn.run(&self.root, &args)?;
        Ok(())
    }

    pub fn unlock(&self, paths: &[String], force: bool) -> Result<()> {
        let mut args: Vec<String> = vec!["unlock".into()];
        if force {
            args.push("--force".into());
        }
        args.push("--".into());
        args.extend(paths.iter().cloned());
        self.svn.run(&self.root, &args)?;
        Ok(())
    }

    pub fn properties(&self, path: &str) -> Result<Vec<SvnProperty>> {
        let target = if path.is_empty() { "." } else { path };
        let out = self
            .svn
            .run(&self.root, ["proplist", "--xml", "-v", "--", target])?;
        xml::parse_proplist_xml(&out.stdout)
    }

    pub fn set_property(&self, path: &str, name: &str, value: &str) -> Result<()> {
        let target = if path.is_empty() { "." } else { path };
        self.svn
            .run(&self.root, ["propset", name, value, "--", target])?;
        Ok(())
    }

    pub fn delete_property(&self, path: &str, name: &str) -> Result<()> {
        let target = if path.is_empty() { "." } else { path };
        self.svn.run(&self.root, ["propdel", name, "--", target])?;
        Ok(())
    }

    pub fn changelist_add(&self, name: &str, paths: &[String]) -> Result<()> {
        let mut args: Vec<&str> = vec!["changelist", name, "--"];
        args.extend(paths.iter().map(String::as_str));
        self.svn.run(&self.root, args)?;
        Ok(())
    }

    pub fn changelist_remove(&self, paths: &[String]) -> Result<()> {
        let mut args: Vec<&str> = vec!["changelist", "--remove", "--"];
        args.extend(paths.iter().map(String::as_str));
        self.svn.run(&self.root, args)?;
        Ok(())
    }

    pub fn cleanup(&self) -> Result<()> {
        self.svn.run(&self.root, ["cleanup"])?;
        Ok(())
    }

    pub fn relocate(&self, new_url: &str) -> Result<()> {
        self.svn.run(&self.root, ["relocate", new_url])?;
        Ok(())
    }
}

/// 检出 SVN 仓库到本地目录并打开。
#[uniffi::export]
pub fn checkout_svn_repository(
    url: String,
    directory: String,
) -> std::result::Result<Arc<Repository>, CoreError> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('-') {
        return Err(CoreError::Parse {
            detail: format!("invalid svn repository url: {url:?}"),
        });
    }
    let svn = SvnExecutable::locate(None)?;
    let dir = Path::new(&directory);
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| CoreError::Io {
            detail: format!("invalid directory: {directory}"),
        })?;
    std::fs::create_dir_all(parent)?;
    svn.run(parent, ["checkout", url, directory.as_str()])?;
    let backend = SvnBackend::open(svn, dir)?;
    Ok(Arc::new(Repository::from_svn(backend)))
}

fn parse_rev_number(rev: &str) -> Result<u64> {
    rev.trim()
        .trim_start_matches(['r', 'R'])
        .parse::<u64>()
        .map_err(|_| CoreError::Parse {
            detail: format!("invalid svn revision: {rev:?}"),
        })
}

/// 向上遍历目录，寻找离 `path` 最近的 `.git` 或 `.svn` 标记，决定该目录应作为哪种 VCS 打开。
pub fn detect_vcs_kind(path: &Path) -> Option<VcsKind> {
    let mut cur = if path.is_file() { path.parent()? } else { path };
    loop {
        if cur.join(".git").exists() {
            return Some(VcsKind::Git);
        }
        if cur.join(".svn").is_dir() {
            return Some(VcsKind::Svn);
        }
        cur = cur.parent()?;
    }
}
