//! Git Log 与提交详情（对应 IDEA Git 工具窗口的 Log 标签页）。

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{CoreError, Result};
use crate::git::log::{self, ChangedFile, RawCommit, RefKind, RefLabel};
use crate::graph::{GraphLayouter, GraphRow};
use crate::repo::Repository;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Enum)]
pub enum LogOrder {
    /// 拓扑顺序，同一分支的提交排在一起（IDEA 的 IntelliSort）。
    #[default]
    Topological,
    /// 按提交时间排序。
    Date,
}

/// Log 筛选条件，对应 IDEA Log 工具栏上的 Branch / User / Date / Paths 筛选与搜索框。
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct LogFilter {
    /// 要显示的分支或修订；为空时显示所有分支、远程分支、标签与 HEAD。
    pub revisions: Vec<String>,
    /// 作者（匹配姓名或邮箱，满足任意一个即可）。
    pub authors: Vec<String>,
    /// 提交时间下限（Unix 秒，含）。
    pub since: Option<i64>,
    /// 提交时间上限（Unix 秒，含）。
    pub until: Option<i64>,
    /// 只显示修改了这些路径的提交（相对仓库根目录）。
    pub paths: Vec<String>,
    /// 在提交信息中搜索（不区分大小写，按字面匹配）。
    pub text: Option<String>,
    pub order: LogOrder,
    /// 最多返回的提交数；0 表示使用默认值。
    pub max_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LogCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author_name: String,
    pub author_email: String,
    pub author_time: i64,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_time: i64,
    pub refs: Vec<RefLabel>,
    pub graph: GraphRow,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LogPage {
    pub commits: Vec<LogCommit>,
    /// 还有更多提交未加载（达到 `max_count`）。
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommitDetails {
    pub hash: String,
    pub parents: Vec<String>,
    /// 完整提交信息（标题 + 正文）。
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub author_time: i64,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_time: i64,
    /// 相对第一个父提交的改动；根提交为全部文件。
    pub files: Vec<ChangedFile>,
}

const DEFAULT_MAX_COUNT: u32 = 2000;

struct LogSessionInner {
    child: Option<Child>,
    reader: Option<BufReader<ChildStdout>>,
    refs: HashMap<String, Vec<RefLabel>>,
    layouter: GraphLayouter,
    buf: Vec<u8>,
    peeked: Option<RawCommit>,
    eof: bool,
    command: String,
    yielded_any: bool,
}

impl LogSessionInner {
    fn kill_child(&mut self) {
        self.reader = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.eof = true;
    }

    fn read_one(&mut self, cancelled: &AtomicBool) -> Result<Option<RawCommit>> {
        if self.eof || cancelled.load(Ordering::Relaxed) {
            self.kill_child();
            return Ok(None);
        }
        loop {
            self.buf.clear();
            let Some(reader) = self.reader.as_mut() else {
                self.eof = true;
                return Ok(None);
            };
            let n = reader.read_until(b'\x1e', &mut self.buf)?;
            if n == 0 {
                self.eof = true;
                self.reader = None;
                if let Some(mut child) = self.child.take() {
                    let mut stderr_text = String::new();
                    if let Some(mut err) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut err, &mut stderr_text);
                    }
                    let status = child.wait()?;
                    if !status.success() && !cancelled.load(Ordering::Relaxed) && !self.yielded_any
                    {
                        return Err(CoreError::CommandFailed {
                            command: self.command.clone(),
                            exit_code: status.code().unwrap_or(-1),
                            stderr: stderr_text.trim().to_owned(),
                        });
                    }
                }
                return Ok(None);
            }
            if let Some(commit) = log::parse_log_record(&self.buf)? {
                self.yielded_any = true;
                return Ok(Some(commit));
            }
        }
    }
}

impl Drop for LogSessionInner {
    fn drop(&mut self) {
        self.kill_child();
    }
}

/// 流式 Git Log 会话：复用单个 `git log` 子进程与 [`GraphLayouter`] 状态，
/// 每次 [`next_page`](Self::next_page) 只增量读取并布局下一页提交，避免翻页时 O(n²) 重算。
#[derive(uniffi::Object)]
pub struct LogSession {
    inner: Mutex<LogSessionInner>,
    cancelled: AtomicBool,
}

#[uniffi::export]
impl LogSession {
    /// 读取下一页提交（最多 `count` 条，0 表示使用默认页大小）。
    pub fn next_page(&self, count: u32) -> std::result::Result<LogPage, CoreError> {
        let limit = if count == 0 { DEFAULT_MAX_COUNT } else { count } as usize;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut commits = Vec::with_capacity(limit.min(512));

        while commits.len() < limit {
            if self.cancelled.load(Ordering::Relaxed) {
                inner.kill_child();
                break;
            }
            let next = match inner.peeked.take() {
                Some(c) => Some(c),
                None => inner.read_one(&self.cancelled)?,
            };
            let Some(c) = next else {
                break;
            };
            let graph = inner.layouter.push(&c.hash, &c.parents);
            let refs = inner.refs.remove(&c.hash).unwrap_or_default();
            commits.push(LogCommit {
                hash: c.hash,
                parents: c.parents,
                subject: c.message,
                author_name: c.author_name,
                author_email: c.author_email,
                author_time: c.author_time,
                committer_name: c.committer_name,
                committer_email: c.committer_email,
                committer_time: c.committer_time,
                refs,
                graph,
            });
        }

        if inner.peeked.is_none() && !inner.eof && !self.cancelled.load(Ordering::Relaxed) {
            inner.peeked = inner.read_one(&self.cancelled)?;
        }
        let has_more = inner.peeked.is_some();
        Ok(LogPage { commits, has_more })
    }

    /// 取消会话并立即终止底层 `git log` 子进程。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.try_lock() {
            inner.kill_child();
        }
    }
}

#[uniffi::export]
impl Repository {
    /// 打开一个流式 Log 会话，适合大数据量滚动分页加载。
    /// `filter.max_count` 为 0 时不限制总条数，由 `LogSession::next_page` 按需读取。
    pub fn open_log(&self, filter: LogFilter) -> std::result::Result<Arc<LogSession>, CoreError> {
        let has_head = self.has_head();
        let cap = (filter.max_count > 0).then_some(filter.max_count);
        let args = log_args(&filter, cap, has_head);
        let command = args.join(" ");
        let mut child = self.git.spawn_stdout(&self.root, &args)?;
        let stdout = child.stdout.take().ok_or_else(|| CoreError::Io {
            detail: "missing stdout from git log".into(),
        })?;
        let refs = self.load_refs(has_head)?;
        Ok(Arc::new(LogSession {
            inner: Mutex::new(LogSessionInner {
                child: Some(child),
                reader: Some(BufReader::with_capacity(64 * 1024, stdout)),
                refs,
                layouter: GraphLayouter::new(),
                buf: Vec::with_capacity(512),
                peeked: None,
                eof: false,
                command,
                yielded_any: false,
            }),
            cancelled: AtomicBool::new(false),
        }))
    }

    pub fn log(&self, filter: LogFilter) -> std::result::Result<LogPage, CoreError> {
        if let Some(svn) = &self.svn {
            return svn.log(&filter);
        }
        let max_count = if filter.max_count == 0 {
            DEFAULT_MAX_COUNT
        } else {
            filter.max_count
        };
        let has_head = self.has_head();
        let args = log_args(&filter, Some(max_count + 1), has_head);

        // 并行执行 `git log` 与引用加载，减少端到端等待时间。
        let (out, mut refs) = std::thread::scope(|s| {
            let refs_handle = s.spawn(|| self.load_refs(has_head));
            let log_res = self.git.run(&self.root, &args);
            let refs_res = refs_handle.join().unwrap_or_else(|_| {
                Err(CoreError::Io {
                    detail: "refs loader thread panicked".into(),
                })
            });
            match (log_res, refs_res) {
                (Ok(out), Ok(refs)) => Ok((out, refs)),
                (Err(e), _) => Err(e),
                (_, Err(e)) => Err(e),
            }
        })?;

        let mut raw = log::parse_log(&out.stdout)?;
        let has_more = raw.len() > max_count as usize;
        raw.truncate(max_count as usize);

        let mut layouter = GraphLayouter::with_capacity(raw.len());
        let commits = raw
            .into_iter()
            .map(|c| {
                let graph = layouter.push(&c.hash, &c.parents);
                LogCommit {
                    refs: refs.remove(&c.hash).unwrap_or_default(),
                    hash: c.hash,
                    parents: c.parents,
                    subject: c.message,
                    author_name: c.author_name,
                    author_email: c.author_email,
                    author_time: c.author_time,
                    committer_name: c.committer_name,
                    committer_email: c.committer_email,
                    committer_time: c.committer_time,
                    graph,
                }
            })
            .collect();
        Ok(LogPage { commits, has_more })
    }

    pub fn commit_details(&self, hash: String) -> std::result::Result<CommitDetails, CoreError> {
        if let Some(svn) = &self.svn {
            return svn.commit_details(&hash);
        }
        validate_hash(&hash)?;
        let out = self.git.run(
            &self.root,
            [
                "show",
                "-s",
                log::DETAILS_FORMAT,
                "--end-of-options",
                hash.as_str(),
            ],
        )?;
        let commit = log::parse_log(&out.stdout)?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Parse {
                detail: format!("no commit for {hash}"),
            })?;

        let mut args = vec![
            "diff-tree",
            "-r",
            "-z",
            "-M",
            "--name-status",
            "--no-commit-id",
        ];
        match commit.parents.first() {
            Some(parent) => {
                args.push(parent.as_str());
                args.push(commit.hash.as_str());
            }
            None => args.extend(["--root", commit.hash.as_str()]),
        }
        let diff = self.git.run(&self.root, &args)?;
        let files = log::parse_name_status(&diff.stdout)?;

        Ok(CommitDetails {
            hash: commit.hash,
            parents: commit.parents,
            message: commit.message,
            author_name: commit.author_name,
            author_email: commit.author_email,
            author_time: commit.author_time,
            committer_name: commit.committer_name,
            committer_email: commit.committer_email,
            committer_time: commit.committer_time,
            files,
        })
    }

    /// 包含该提交的本地与远程分支（IDEA 详情面板中的 “In N branches”）。
    pub fn branches_containing(&self, hash: String) -> std::result::Result<Vec<String>, CoreError> {
        validate_hash(&hash)?;
        let contains = format!("--contains={hash}");
        let out = self.git.run(
            &self.root,
            [
                "for-each-ref",
                contains.as_str(),
                "--format=%(refname:short)",
                "refs/heads",
                "refs/remotes",
            ],
        )?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty() && !l.ends_with("/HEAD"))
            .map(str::to_owned)
            .collect())
    }
}

impl Repository {
    fn load_refs(&self, has_head: bool) -> Result<HashMap<String, Vec<RefLabel>>> {
        let refs_out = self.git.run(&self.root, log::REFS_ARGS)?;
        let current = self.current_branch();
        let mut refs = log::parse_refs(&refs_out.stdout, current.as_deref());
        if current.is_none() && has_head {
            // 分离 HEAD：在当前提交上显示 HEAD 标签。
            let head = self.git.run(&self.root, ["rev-parse", "HEAD"])?;
            let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
            refs.entry(head).or_default().insert(
                0,
                RefLabel {
                    name: "HEAD".into(),
                    kind: RefKind::Head,
                    is_current: true,
                },
            );
        }
        Ok(refs)
    }
}

fn log_args(filter: &LogFilter, max_count: Option<u32>, has_head: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "log".into(),
        match filter.order {
            LogOrder::Topological => "--topo-order".into(),
            LogOrder::Date => "--date-order".into(),
        },
    ];
    if let Some(limit) = max_count {
        args.push(format!("--max-count={limit}"));
    }
    args.push(log::LOG_FORMAT.into());
    for author in &filter.authors {
        args.push(format!("--author={author}"));
    }
    if let Some(text) = filter.text.as_deref().filter(|t| !t.trim().is_empty()) {
        args.push(format!("--grep={text}"));
    }
    if !filter.authors.is_empty() || filter.text.is_some() {
        args.push("--fixed-strings".into());
        args.push("--regexp-ignore-case".into());
    }
    // `--max-age` / `--min-age` 直接接受 Unix 时间戳，避免日期字符串解析的歧义。
    if let Some(since) = filter.since {
        args.push(format!("--max-age={since}"));
    }
    if let Some(until) = filter.until {
        args.push(format!("--min-age={until}"));
    }
    if !filter.paths.is_empty() {
        // 按路径筛选时改写父提交，使提交图仍然连贯。
        args.push("--parents".into());
    }

    // `--branches` 等是选项，必须放在 `--end-of-options` 之前；其后的内容一律按修订名解析。
    if filter.revisions.is_empty() {
        args.extend(["--branches", "--remotes", "--tags"].map(String::from));
    }
    args.push("--end-of-options".into());
    if filter.revisions.is_empty() {
        if has_head {
            args.push("HEAD".into());
        }
    } else {
        args.extend(filter.revisions.iter().cloned());
    }
    if !filter.paths.is_empty() {
        args.push("--".into());
        args.extend(filter.paths.iter().cloned());
    }
    args
}

/// 只接受十六进制提交哈希（或其前缀），避免把任意字符串当作 git 参数。
fn validate_hash(hash: &str) -> Result<()> {
    if (4..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(CoreError::Parse {
            detail: format!("invalid commit hash: {hash:?}"),
        })
    }
}
