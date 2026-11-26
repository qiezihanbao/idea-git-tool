//! 定位、检测、按需引导安装并调用系统 `svn` 可执行文件。
//!
//! 关键约定（见 docs/DECISIONS.md 第 20 项）：
//! - 最低支持 SVN 1.10（支持 `--password-from-stdin`）；
//! - 始终传递 `--non-interactive`，绝不设置 `LC_ALL=C`（避免中文路径被转义或报错）；
//! - 本机缺失 `svn` 时返回 `CoreError::SvnNotFound`，并提供 `svn_install_plan` / `install_svn_cli`
//!   按本机包管理器（winget / choco / scoop / brew）按需临时安装。

use std::ffi::OsStr;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::RwLock;
use std::time::{Instant, SystemTime};

use crate::console;
use crate::error::{CoreError, Result};

/// 支持的最低 SVN 版本（见 docs/DECISIONS.md 第 20 项）。
pub const MIN_SVN_VERSION: SvnVersion = SvnVersion {
    major: 1,
    minor: 10,
    patch: 0,
};

/// 可通过环境变量覆盖 svn 路径（优先级最高）。
pub const SVN_PATH_ENV: &str = "GITDECK_SVN";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SvnVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SvnVersion {
    /// 解析 `svn --version --quiet` 输出（如 `1.14.3`、`1.10.6-SlikSvn`）。
    pub fn parse(output: &str) -> Option<Self> {
        let first = output.trim().lines().next()?.trim();
        let mut nums = first
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u32>().ok());
        Some(SvnVersion {
            major: nums.next()??,
            minor: nums.next()??,
            patch: nums.next().flatten().unwrap_or(0),
        })
    }
}

impl fmt::Display for SvnVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// 本机 svn 的信息，用于设置页展示与启动/打开 SVN 仓库时的环境检查。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SvnInfo {
    pub path: String,
    pub version: String,
}

/// 当本机未安装 svn 时，返回给 UI 的按需安装方案。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SvnInstallPlan {
    /// 本机是否检测到可用的包管理器（支持一键临时安装）。
    pub can_auto_install: bool,
    /// 检测到的包管理器名（如 `winget`、`choco`、`scoop`、`brew`）。
    pub package_manager: Option<String>,
    /// 将要执行的安装命令（供 UI 展示确认）。
    pub command_preview: Option<String>,
    /// 手动下载安装页面链接。
    pub download_url: String,
}

#[derive(Debug)]
pub struct SvnOutput {
    pub stdout: Vec<u8>,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct SvnExecutable {
    path: PathBuf,
    version: SvnVersion,
}

impl SvnExecutable {
    /// 按优先级查找 svn：显式路径 → 设置路径 → `GITDECK_SVN` → PATH → 常见安装目录。
    pub fn locate(explicit: Option<&Path>) -> Result<Self> {
        let preferred = PREFERRED_SVN.read().ok().and_then(|p| p.clone());
        let candidate = explicit
            .map(Path::to_path_buf)
            .or(preferred)
            .or_else(|| std::env::var_os(SVN_PATH_ENV).map(PathBuf::from))
            .or_else(|| which::which("svn").ok())
            .or_else(find_common_svn)
            .ok_or(CoreError::SvnNotFound)?;
        Self::from_path(candidate)
    }

    pub fn from_path(path: PathBuf) -> Result<Self> {
        let output = base_command(&path)
            .args(["--version", "--quiet"])
            .output()
            .map_err(|_| CoreError::SvnNotFound)?;
        if !output.status.success() {
            return Err(CoreError::SvnNotFound);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let version = SvnVersion::parse(&text).ok_or_else(|| CoreError::Parse {
            detail: format!(
                "unrecognized `svn --version --quiet` output: {}",
                text.trim()
            ),
        })?;
        if version < MIN_SVN_VERSION {
            return Err(CoreError::SvnTooOld {
                found: version.to_string(),
                required: MIN_SVN_VERSION.to_string(),
            });
        }
        Ok(SvnExecutable { path, version })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> SvnVersion {
        self.version
    }

    /// 执行 svn 命令（自动附加 `--non-interactive`，若设置了会话凭据则注入 `--username` + `--password-from-stdin`）。
    pub fn run<I, S>(&self, cwd: &Path, args: I) -> Result<SvnOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec(cwd, args, None)
    }

    fn exec<I, S>(&self, cwd: &Path, args: I, extra_stdin: Option<&[u8]>) -> Result<SvnOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut full_args: Vec<std::ffi::OsString> =
            args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let display_args: Vec<String> = std::iter::once("svn".to_owned())
            .chain(full_args.iter().map(|a| a.to_string_lossy().into_owned()))
            .collect();

        full_args.push("--non-interactive".into());

        // 若用户提供了会话凭据且未传自定义 stdin，则经 --password-from-stdin 安全注入密码。
        let mut stdin_bytes = extra_stdin.map(|b| b.to_vec());
        if stdin_bytes.is_none()
            && let Ok(guard) = SVN_CREDENTIALS.read()
            && let Some((ref user, ref pass)) = *guard
        {
            full_args.push("--username".into());
            full_args.push(user.into());
            full_args.push("--password-from-stdin".into());
            stdin_bytes = Some(pass.as_bytes().to_vec());
        }

        let started = SystemTime::now();
        let timer = Instant::now();
        let mut child = base_command(&self.path)
            .args(&full_args)
            .current_dir(cwd)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let writer = match (stdin_bytes, child.stdin.take()) {
            (Some(data), Some(mut stdin)) => {
                Some(std::thread::spawn(move || stdin.write_all(&data)))
            }
            _ => None,
        };
        let output = child.wait_with_output()?;
        if let Some(w) = writer {
            let _ = w.join();
        }

        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let exit_code = output.status.code().unwrap_or(-1);
        console::record(
            &cwd.to_string_lossy(),
            &display_args,
            started,
            timer.elapsed(),
            exit_code,
            &stderr,
        );

        if !output.status.success() {
            return Err(CoreError::CommandFailed {
                command: display_args.join(" "),
                exit_code,
                stderr: stderr.trim().to_owned(),
            }
            .classify_svn());
        }
        Ok(SvnOutput {
            stdout: output.stdout,
            stderr,
        })
    }
}

static PREFERRED_SVN: RwLock<Option<PathBuf>> = RwLock::new(None);
static SVN_CREDENTIALS: RwLock<Option<(String, String)>> = RwLock::new(None);

#[uniffi::export]
pub fn set_svn_executable(path: Option<String>) {
    if let Ok(mut preferred) = PREFERRED_SVN.write() {
        *preferred = path.filter(|p| !p.trim().is_empty()).map(PathBuf::from);
    }
}

/// 设置内存中的 SVN 会话凭据（用于认证失败后的重试；传 `None` 清除）。
#[uniffi::export]
pub fn set_svn_credentials(username: Option<String>, password: Option<String>) {
    if let Ok(mut guard) = SVN_CREDENTIALS.write() {
        *guard = match (username, password) {
            (Some(u), Some(p)) if !u.is_empty() => Some((u, p)),
            _ => None,
        };
    }
}

#[uniffi::export]
pub fn svn_info() -> std::result::Result<SvnInfo, CoreError> {
    let svn = SvnExecutable::locate(None)?;
    Ok(SvnInfo {
        path: svn.path().to_string_lossy().into_owned(),
        version: svn.version().to_string(),
    })
}

#[uniffi::export]
pub fn svn_info_at(path: String) -> std::result::Result<SvnInfo, CoreError> {
    let svn = SvnExecutable::from_path(PathBuf::from(&path))?;
    Ok(SvnInfo {
        path,
        version: svn.version().to_string(),
    })
}

#[uniffi::export]
pub fn svn_candidates() -> Vec<SvnInfo> {
    let mut paths: Vec<PathBuf> = which::which_all("svn")
        .map(|it| it.collect())
        .unwrap_or_default();
    paths.extend(common_svn_paths());
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| p.is_file())
        .filter(|p| seen.insert(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
        .filter_map(|p| {
            let svn = SvnExecutable::from_path(p.clone()).ok()?;
            Some(SvnInfo {
                path: p.to_string_lossy().into_owned(),
                version: svn.version().to_string(),
            })
        })
        .collect()
}

/// 检测本机可用的包管理器，生成按需安装 SVN CLI 的方案。
#[uniffi::export]
pub fn svn_install_plan() -> SvnInstallPlan {
    #[cfg(windows)]
    {
        let download_url = "https://sliksvn.com/download/".to_owned();
        if which::which("winget").is_ok() {
            return SvnInstallPlan {
                can_auto_install: true,
                package_manager: Some("winget".into()),
                command_preview: Some(
                    "winget install --id Slik.Subversion --accept-source-agreements --accept-package-agreements"
                        .into(),
                ),
                download_url,
            };
        }
        if which::which("choco").is_ok() {
            return SvnInstallPlan {
                can_auto_install: true,
                package_manager: Some("choco".into()),
                command_preview: Some("choco install sliksvn -y".into()),
                download_url,
            };
        }
        if which::which("scoop").is_ok() {
            return SvnInstallPlan {
                can_auto_install: true,
                package_manager: Some("scoop".into()),
                command_preview: Some("scoop install svn".into()),
                download_url,
            };
        }
        SvnInstallPlan {
            can_auto_install: false,
            package_manager: None,
            command_preview: None,
            download_url,
        }
    }
    #[cfg(target_os = "macos")]
    {
        let download_url = "https://subversion.apache.org/packages.html#osx".to_owned();
        if which::which("brew").is_ok() || Path::new("/opt/homebrew/bin/brew").is_file() {
            return SvnInstallPlan {
                can_auto_install: true,
                package_manager: Some("brew".into()),
                command_preview: Some("brew install subversion".into()),
                download_url,
            };
        }
        SvnInstallPlan {
            can_auto_install: false,
            package_manager: None,
            command_preview: None,
            download_url,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        SvnInstallPlan {
            can_auto_install: false,
            package_manager: None,
            command_preview: None,
            download_url: "https://subversion.apache.org/packages.html".to_owned(),
        }
    }
}

/// 按本机检测到的包管理器执行一次按需安装，成功后返回安装好的 `SvnInfo`。
#[uniffi::export]
pub fn install_svn_cli() -> std::result::Result<SvnInfo, CoreError> {
    if let Ok(info) = svn_info() {
        return Ok(info);
    }
    let plan = svn_install_plan();
    let Some(pm) = plan.package_manager.as_deref() else {
        return Err(CoreError::SvnNotFound);
    };

    let (program, args): (&str, Vec<&str>) = match pm {
        "winget" => (
            "winget",
            vec![
                "install",
                "--id",
                "Slik.Subversion",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ],
        ),
        "choco" => ("choco", vec!["install", "sliksvn", "-y"]),
        "scoop" => ("scoop", vec!["install", "svn"]),
        "brew" => ("brew", vec!["install", "subversion"]),
        _ => return Err(CoreError::SvnNotFound),
    };

    let output = base_command(Path::new(program)).args(&args).output()?;
    if !output.status.success() {
        return Err(CoreError::CommandFailed {
            command: format!("{program} {}", args.join(" ")),
            exit_code: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    svn_info()
}

fn find_common_svn() -> Option<PathBuf> {
    common_svn_paths().into_iter().find(|p| p.is_file())
}

fn common_svn_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut paths = vec![
            PathBuf::from(r"C:\Program Files\SlikSvn\bin\svn.exe"),
            PathBuf::from(r"C:\Program Files\TortoiseSVN\bin\svn.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Subversion\bin\svn.exe"),
            PathBuf::from(r"C:\Program Files\Subversion\bin\svn.exe"),
        ];
        if let Ok(profile) = std::env::var("USERPROFILE") {
            paths.push(PathBuf::from(profile).join(r"scoop\shims\svn.exe"));
        }
        paths
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            PathBuf::from("/opt/homebrew/bin/svn"),
            PathBuf::from("/usr/local/bin/svn"),
            PathBuf::from("/usr/bin/svn"),
        ]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        vec![
            PathBuf::from("/usr/bin/svn"),
            PathBuf::from("/usr/local/bin/svn"),
        ]
    }
}

fn base_command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    // 注意：不对 svn 设置 LC_ALL=C，避免非 ASCII / 中文路径被转义或失败。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_svn_version_strings() {
        assert_eq!(
            SvnVersion::parse("1.14.3\n"),
            Some(SvnVersion {
                major: 1,
                minor: 14,
                patch: 3
            })
        );
        assert_eq!(
            SvnVersion::parse("1.10.6-SlikSvn"),
            Some(SvnVersion {
                major: 1,
                minor: 10,
                patch: 6
            })
        );
        assert!(SvnVersion::parse("1.9.7").unwrap() < MIN_SVN_VERSION);
        assert!(SvnVersion::parse("1.10.0").unwrap() >= MIN_SVN_VERSION);
    }

    #[test]
    fn install_plan_always_provides_download_url() {
        let plan = svn_install_plan();
        assert!(plan.download_url.starts_with("https://"));
    }
}
