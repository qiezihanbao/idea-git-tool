use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{CoreError, Result};
use crate::git::branches::{self, BranchRef};
use crate::git::runner::GitExecutable;
use crate::git::status::{self, RepoStatus, RepositoryState};
use crate::stash::StashEntry;
use crate::tags::TagInfo;

/// 仓库刷新范围：根据文件系统变更类型分级刷新，避免工作区改一个文件就重查全部分支/标签/储藏。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RefreshScope {
    /// 仅刷新工作区状态（工作区文件或 `.git/index` 变化）。
    StatusOnly,
    /// 刷新状态、分支与标签（`.git/HEAD`、`refs/`、`packed-refs` 变化）。
    StatusAndRefs,
    /// 全量刷新（状态、分支、标签、储藏）。
    All,
}

/// 一次并发刷新返回的快照；未请求的部分为 `None`，UI 保留原有值。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RepoSnapshot {
    pub status: RepoStatus,
    pub branches: Option<Vec<BranchRef>>,
    pub tags: Option<Vec<TagInfo>>,
    pub stashes: Option<Vec<StashEntry>>,
}

/// 本机 git 的信息，用于设置页展示与启动时的环境检查。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GitInfo {
    pub path: String,
    pub version: String,
}

#[uniffi::export]
pub fn git_info() -> std::result::Result<GitInfo, CoreError> {
    let git = GitExecutable::locate(None)?;
    Ok(GitInfo {
        path: git.path().to_string_lossy().into_owned(),
        version: git.version().to_string(),
    })
}

/// 检查指定的 git 可执行文件（设置页的 “Test”）：返回其版本，版本过低或不可执行时报错。
#[uniffi::export]
pub fn git_info_at(path: String) -> std::result::Result<GitInfo, CoreError> {
    let git = GitExecutable::from_path(PathBuf::from(&path))?;
    Ok(GitInfo {
        path,
        version: git.version().to_string(),
    })
}

/// 本机常见位置上可用的 git（设置页的候选列表）：PATH 中的、Homebrew、Xcode 命令行工具等。
#[uniffi::export]
pub fn git_candidates() -> Vec<GitInfo> {
    let mut paths: Vec<PathBuf> = which::which_all("git")
        .map(|it| it.collect())
        .unwrap_or_default();
    #[cfg(target_os = "macos")]
    paths.extend(
        [
            "/opt/homebrew/bin/git",
            "/usr/local/bin/git",
            "/usr/bin/git",
            "/Library/Developer/CommandLineTools/usr/bin/git",
        ]
        .map(PathBuf::from),
    );
    #[cfg(windows)]
    paths.extend(
        [
            r"C:\Program Files\Git\cmd\git.exe",
            r"C:\Program Files (x86)\Git\cmd\git.exe",
        ]
        .map(PathBuf::from),
    );
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| p.is_file())
        .filter(|p| seen.insert(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
        .filter_map(|p| {
            let git = GitExecutable::from_path(p.clone()).ok()?;
            Some(GitInfo {
                path: p.to_string_lossy().into_owned(),
                version: git.version().to_string(),
            })
        })
        .collect()
}

/// 一个已打开的工作区仓库。方法均为阻塞调用，UI 侧应在后台线程调用。
#[derive(Debug, uniffi::Object)]
pub struct Repository {
    pub(crate) git: GitExecutable,
    pub(crate) root: PathBuf,
    /// 当前工作树的 git 目录（链接工作树时为 `.git/worktrees/<name>`）。
    pub(crate) git_dir: PathBuf,
}

#[uniffi::export]
impl Repository {
    /// 打开 `path` 所在的仓库；`path` 可以是仓库内任意子目录。
    #[uniffi::constructor]
    pub fn open(path: String) -> std::result::Result<Arc<Self>, CoreError> {
        let git = GitExecutable::locate(None)?;
        Self::open_with(git, Path::new(&path)).map(Arc::new)
    }

    /// 在 `path` 初始化新仓库并打开。
    #[uniffi::constructor]
    pub fn init(path: String) -> std::result::Result<Arc<Self>, CoreError> {
        let git = GitExecutable::locate(None)?;
        let dir = Path::new(&path);
        std::fs::create_dir_all(dir)?;
        git.run(dir, ["init"])?;
        Self::open_with(git, dir).map(Arc::new)
    }

    /// 仓库工作区根目录的绝对路径。
    pub fn root(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    pub fn status(&self) -> std::result::Result<RepoStatus, CoreError> {
        let out = self.git.run(&self.root, status::STATUS_ARGS)?;
        let mut status = status::parse_status_v2(&out.stdout)?;
        status.state = self.state();
        Ok(status)
    }

    pub fn branches(&self) -> std::result::Result<Vec<BranchRef>, CoreError> {
        let out = self.git.run(&self.root, branches::BRANCH_ARGS)?;
        branches::parse_branches(&out.stdout)
    }

    /// 按范围并发刷新仓库状态，减少串行启动 git 子进程的延迟。
    pub fn refresh_snapshot(
        &self,
        scope: RefreshScope,
    ) -> std::result::Result<RepoSnapshot, CoreError> {
        if scope == RefreshScope::StatusOnly {
            return Ok(RepoSnapshot {
                status: self.status()?,
                branches: None,
                tags: None,
                stashes: None,
            });
        }
        let include_stashes = scope == RefreshScope::All;
        std::thread::scope(|s| {
            let status_h = s.spawn(|| self.status());
            let branches_h = s.spawn(|| self.branches());
            let tags_h = s.spawn(|| self.tags());
            let stashes_h = include_stashes.then(|| s.spawn(|| self.stashes()));

            let status = status_h.join().unwrap_or_else(|_| {
                Err(CoreError::Io {
                    detail: "status thread panicked".into(),
                })
            })?;
            let branches = branches_h.join().unwrap_or_else(|_| {
                Err(CoreError::Io {
                    detail: "branches thread panicked".into(),
                })
            })?;
            let tags = tags_h.join().unwrap_or_else(|_| {
                Err(CoreError::Io {
                    detail: "tags thread panicked".into(),
                })
            })?;
            let stashes = match stashes_h {
                Some(h) => Some(h.join().unwrap_or_else(|_| {
                    Err(CoreError::Io {
                        detail: "stashes thread panicked".into(),
                    })
                })?),
                None => None,
            };
            Ok(RepoSnapshot {
                status,
                branches: Some(branches),
                tags: Some(tags),
                stashes,
            })
        })
    }

    /// 批量判断相对路径中哪些被 `.gitignore` 忽略（供 FileWatcher 过滤构建产物噪声）。
    pub fn ignored_paths(&self, paths: Vec<String>) -> Vec<String> {
        if paths.is_empty() {
            return Vec::new();
        }
        let mut input = Vec::with_capacity(paths.iter().map(|p| p.len() + 1).sum());
        for path in &paths {
            let normalized = path.replace('\\', "/");
            if !normalized.is_empty() {
                input.extend_from_slice(normalized.as_bytes());
                input.push(0);
            }
        }
        if input.is_empty() {
            return Vec::new();
        }
        // `git check-ignore --stdin -z` 不接受 `--literal-pathspecs`，且无匹配项时返回 1。
        let Ok(out) = self.git.run_stdin_with_exit_codes(
            &self.root,
            ["check-ignore", "--stdin", "-z"],
            &input,
            &[1],
        ) else {
            return Vec::new();
        };
        out.stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect()
    }
}

/// 克隆 `url` 到 `directory`（不能已存在且非空），完成后打开。认证经 askpass 弹窗。
#[uniffi::export]
pub fn clone_repository(
    url: String,
    directory: String,
) -> std::result::Result<Arc<Repository>, CoreError> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('-') {
        return Err(CoreError::Parse {
            detail: format!("invalid repository url: {url:?}"),
        });
    }
    let git = GitExecutable::locate(None)?;
    let dir = Path::new(&directory);
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| CoreError::Io {
            detail: format!("invalid directory: {directory}"),
        })?;
    std::fs::create_dir_all(parent)?;
    git.run(parent, ["clone", "--", url, directory.as_str()])
        .map_err(CoreError::classify_remote)?;
    Repository::open_with(git, dir).map(Arc::new)
}

/// 从仓库地址推断默认的目录名（`https://host/team/app.git` → `app`）。
#[uniffi::export]
pub fn clone_directory_name(url: String) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':', '\\']).next().unwrap_or(trimmed);
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name.is_empty() {
        "repository".into()
    } else {
        name.to_owned()
    }
}

impl Repository {
    pub fn open_with(git: GitExecutable, path: &Path) -> Result<Self> {
        let not_a_repo = || CoreError::NotARepository {
            path: path.to_string_lossy().into_owned(),
        };
        if !path.is_dir() {
            return Err(not_a_repo());
        }
        let out = git
            .run(path, ["rev-parse", "--show-toplevel", "--absolute-git-dir"])
            .map_err(|err| match err {
                CoreError::CommandFailed { .. } => not_a_repo(),
                other => other,
            })?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let (Some(root), Some(git_dir)) = (lines.next(), lines.next()) else {
            return Err(not_a_repo());
        };
        Ok(Repository {
            git,
            root: PathBuf::from(root),
            git_dir: PathBuf::from(git_dir),
        })
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// 根据 git 目录中的标记文件判断正在进行的操作（与 git 自身的提示逻辑一致）。
    pub fn state(&self) -> RepositoryState {
        let exists = |name: &str| self.git_dir.join(name).exists();
        if exists("rebase-merge") || exists("rebase-apply") {
            RepositoryState::Rebasing
        } else if exists("MERGE_HEAD") {
            RepositoryState::Merging
        } else if exists("CHERRY_PICK_HEAD") {
            RepositoryState::CherryPicking
        } else if exists("REVERT_HEAD") {
            RepositoryState::Reverting
        } else {
            RepositoryState::Normal
        }
    }

    /// HEAD 是否指向一个已存在的提交（空仓库返回 false）。
    pub(crate) fn has_head(&self) -> bool {
        self.git
            .run(
                &self.root,
                ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            )
            .is_ok()
    }
}
