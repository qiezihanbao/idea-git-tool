//! Git LFS 支持：状态与追踪规则、LFS 文件列表、拉取/获取、文件锁管理与指针检测。

use serde::Deserialize;

use crate::error::{CoreError, Result};
use crate::repo::{Repository, VcsKind};

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LfsStatus {
    /// 本机是否安装了 `git-lfs`。
    pub installed: bool,
    pub version: Option<String>,
    /// 当前仓库是否已启用 LFS（存在 `.git/lfs` 或 `.gitattributes` 含 `filter=lfs`）。
    pub enabled_in_repo: bool,
    /// `.gitattributes` 中配置了 `filter=lfs` 的路径模式。
    pub tracked_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LfsFile {
    pub oid: String,
    pub path: String,
    /// true 表示本地已下载实际大文件（`*`），false 表示仅为指针（`-`）。
    pub downloaded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LfsLock {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub locked_at: String,
}

/// 判断文本内容是否为 Git LFS 指针文件（用于 Diff 提示）。
#[uniffi::export]
pub fn is_lfs_pointer(content: String) -> bool {
    content.starts_with("version https://git-lfs.github.com/spec/v1")
        && content.contains("\noid sha256:")
        && content.contains("\nsize ")
}

#[uniffi::export]
impl Repository {
    pub fn lfs_status(&self) -> std::result::Result<LfsStatus, CoreError> {
        if self.kind != VcsKind::Git {
            return Err(CoreError::Unsupported {
                operation: "lfs_status".into(),
            });
        }
        let version = self
            .git
            .run(&self.root, ["lfs", "version"])
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .next()
                    .map(str::to_owned)
            });
        let tracked_patterns = read_lfs_patterns(&self.root.join(".gitattributes"));
        let enabled_in_repo = !tracked_patterns.is_empty() || self.git_dir.join("lfs").is_dir();
        Ok(LfsStatus {
            installed: version.is_some(),
            version,
            enabled_in_repo,
            tracked_patterns,
        })
    }

    pub fn lfs_install(&self) -> std::result::Result<(), CoreError> {
        self.git.run(&self.root, ["lfs", "install", "--local"])?;
        Ok(())
    }

    pub fn lfs_files(&self) -> std::result::Result<Vec<LfsFile>, CoreError> {
        let out = self.git.run(&self.root, ["lfs", "ls-files", "-l"])?;
        Ok(parse_ls_files(&String::from_utf8_lossy(&out.stdout)))
    }

    pub fn lfs_locks(&self) -> std::result::Result<Vec<LfsLock>, CoreError> {
        let out = self.git.run(&self.root, ["lfs", "locks", "--json"])?;
        parse_locks_json(&out.stdout)
    }

    pub fn lfs_pull(&self) -> std::result::Result<String, CoreError> {
        let out = self
            .git
            .run(&self.root, ["lfs", "pull"])
            .map_err(CoreError::classify_remote)?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    pub fn lfs_fetch(&self) -> std::result::Result<String, CoreError> {
        let out = self
            .git
            .run(&self.root, ["lfs", "fetch"])
            .map_err(CoreError::classify_remote)?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    pub fn lfs_track(&self, pattern: String) -> std::result::Result<(), CoreError> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.starts_with('-') {
            return Err(CoreError::Parse {
                detail: format!("invalid lfs pattern: {pattern:?}"),
            });
        }
        self.git.run(&self.root, ["lfs", "track", "--", pattern])?;
        Ok(())
    }

    pub fn lfs_untrack(&self, pattern: String) -> std::result::Result<(), CoreError> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.starts_with('-') {
            return Err(CoreError::Parse {
                detail: format!("invalid lfs pattern: {pattern:?}"),
            });
        }
        self.git
            .run(&self.root, ["lfs", "untrack", "--", pattern])?;
        Ok(())
    }

    pub fn lfs_lock(&self, path: String) -> std::result::Result<(), CoreError> {
        self.git
            .run(&self.root, ["lfs", "lock", "--", path.as_str()])
            .map_err(CoreError::classify_remote)?;
        Ok(())
    }

    pub fn lfs_unlock(&self, path: String, force: bool) -> std::result::Result<(), CoreError> {
        let mut args = vec!["lfs", "unlock"];
        if force {
            args.push("--force");
        }
        args.extend(["--", path.as_str()]);
        self.git
            .run(&self.root, args)
            .map_err(CoreError::classify_remote)?;
        Ok(())
    }
}

fn read_lfs_patterns(path: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_gitattributes_lfs(&text)
}

fn parse_gitattributes_lfs(text: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.contains("filter=lfs")
            && let Some(pattern) = trimmed.split_whitespace().next()
        {
            patterns.push(pattern.to_owned());
        }
    }
    patterns
}

/// 解析 `git lfs ls-files -l`：`<oid> * <path>` 或 `<oid> - <path>`。
fn parse_ls_files(output: &str) -> Vec<LfsFile> {
    let mut files = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        let Some((oid, rest)) = line.split_once(' ') else {
            continue;
        };
        let (downloaded, path) = if let Some(p) = rest.strip_prefix("* ") {
            (true, p)
        } else if let Some(p) = rest.strip_prefix("- ") {
            (false, p)
        } else {
            continue;
        };
        files.push(LfsFile {
            oid: oid.to_owned(),
            path: path.to_owned(),
            downloaded,
        });
    }
    files
}

#[derive(Deserialize)]
struct RawLockOwner {
    name: String,
}

#[derive(Deserialize)]
struct RawLock {
    id: String,
    path: String,
    #[serde(default)]
    owner: Option<RawLockOwner>,
    #[serde(default)]
    locked_at: String,
}

fn parse_locks_json(bytes: &[u8]) -> Result<Vec<LfsLock>> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let raw: Vec<RawLock> = serde_json::from_str(trimmed).map_err(|e| CoreError::Parse {
        detail: format!("failed to parse `git lfs locks --json`: {e}"),
    })?;
    Ok(raw
        .into_iter()
        .map(|l| LfsLock {
            id: l.id,
            path: l.path,
            owner: l.owner.map(|o| o.name).unwrap_or_default(),
            locked_at: l.locked_at,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_lfs_pointer() {
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";
        assert!(is_lfs_pointer(pointer.into()));
        assert!(!is_lfs_pointer("fn main() {}".into()));
    }

    #[test]
    fn parses_ls_files_and_gitattributes_and_locks() {
        let ls =
            "0123456789abcdef * assets/hero image.png\nabcdef0123456789 - models/weights.bin\n";
        let files = parse_ls_files(ls);
        assert_eq!(files.len(), 2);
        assert!(files[0].downloaded);
        assert_eq!(files[0].path, "assets/hero image.png");
        assert!(!files[1].downloaded);

        let attrs =
            "# comment\n*.psd filter=lfs diff=lfs merge=lfs -text\n*.rs text\n*.bin filter=lfs\n";
        assert_eq!(parse_gitattributes_lfs(attrs), ["*.psd", "*.bin"]);

        let locks_json = br#"[{"id":"1","path":"assets/a.png","owner":{"name":"Alice"},"locked_at":"2026-01-01T00:00:00Z"}]"#;
        let locks = parse_locks_json(locks_json).unwrap();
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].owner, "Alice");
    }
}
