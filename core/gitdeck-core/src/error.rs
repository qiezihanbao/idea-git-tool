/// 核心对外暴露的错误。
///
/// 每个变体即一个错误码，UI 层按变体映射到本地化文案，
/// 这里的 `#[error]` 文本只用于日志与调试，不直接展示给用户。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    #[error("git executable not found")]
    GitNotFound,

    #[error("git {found} is too old; {required} or newer is required")]
    GitTooOld { found: String, required: String },

    #[error("not a git repository: {path}")]
    NotARepository { path: String },

    #[error("`git {command}` failed with exit code {exit_code}: {stderr}")]
    CommandFailed {
        command: String,
        exit_code: i32,
        stderr: String,
    },

    #[error("failed to parse git output: {detail}")]
    Parse { detail: String },

    #[error("I/O error: {detail}")]
    Io { detail: String },

    #[error("commit message is empty")]
    EmptyCommitMessage,

    #[error("no files selected to commit")]
    NothingToCommit,

    #[error("invalid branch name: {name}")]
    InvalidBranchName { name: String },

    #[error("invalid tag name: {name}")]
    InvalidTagName { name: String },

    /// 签出、合并等操作会覆盖未提交的改动；UI 据此提供 Smart / Force 选项。
    #[error("local changes would be overwritten: {files:?}")]
    LocalChangesWouldBeOverwritten { files: Vec<String> },

    #[error("branch {name} is not fully merged")]
    BranchNotFullyMerged { name: String },

    #[error("branch {branch} has no upstream branch")]
    NoUpstream { branch: String },

    #[error("HEAD is detached")]
    DetachedHead,

    #[error("push rejected: {reason}")]
    PushRejected { reason: String },

    #[error("authentication failed: {detail}")]
    AuthenticationFailed { detail: String },

    /// 交互式变基的范围内包含合并提交（会被线性化），暂不支持。
    #[error("the commits to rebase contain merge commits")]
    RebaseWithMerges,

    /// 交互式变基的步骤无效，例如第一个提交被设为压缩 / 修整。
    #[error("invalid rebase plan: {detail}")]
    InvalidRebasePlan { detail: String },

    /// 无法连接模型服务（DNS、TLS、超时等）。
    #[error("AI network error: {detail}")]
    AiNetwork { detail: String },

    /// API Key 无效或无权访问（HTTP 401 / 403）。
    #[error("AI authentication failed: {message}")]
    AiAuthenticationFailed { message: String },

    /// 模型服务返回错误；`status` 为 HTTP 状态码（429 限流、529 过载等），流中途的错误按对应状态码给出。
    #[error("AI request failed ({status}): {message}")]
    AiRequestFailed { status: u16, message: String },

    /// 模型拒绝处理请求（`stop_reason: refusal`）。
    #[error("AI model declined the request ({category:?})")]
    AiRefused { category: Option<String> },

    /// 模型的输出不符合预期格式。
    #[error("unexpected AI response: {detail}")]
    AiInvalidResponse { detail: String },

    /// 本机未找到所选的 AI CLI，或指定的可执行文件不可用。
    #[error("AI CLI not found: {name}")]
    AiCliNotFound { name: String },

    /// 本机 AI CLI 启动失败、异常退出或输出无法解析。
    #[error("AI CLI failed: {message}")]
    AiCliFailed { message: String },

    #[error("AI task cancelled")]
    AiCancelled,

    /// 当前仓库类型（如 SVN）不支持该操作。
    #[error("operation not supported by this VCS: {operation}")]
    Unsupported { operation: String },

    /// 本机未找到 svn 可执行文件（UI 据此提示按需/临时安装或指定路径）。
    #[error("svn executable not found")]
    SvnNotFound,

    #[error("svn {found} is too old; {required} or newer is required")]
    SvnTooOld { found: String, required: String },

    /// SVN 工作副本被锁（E155004），需执行 Cleanup。
    #[error("svn working copy is locked: {detail}")]
    SvnWorkingCopyLocked { detail: String },

    /// SVN 工作副本过旧（E155011 / E160028），提交前需先 Update。
    #[error("svn working copy is out of date: {detail}")]
    SvnOutOfDate { detail: String },

    /// SVN 存在未解决冲突（E155015）。
    #[error("svn conflict: {detail}")]
    SvnConflict { detail: String },

    /// SVN 需要认证凭据（E170001 / E215004）。
    #[error("svn authentication required: {detail}")]
    SvnAuthRequired { detail: String },

    /// SVN 服务器 SSL 证书未受信任（E230001）。
    #[error("svn certificate untrusted: {detail}")]
    SvnCertificate { detail: String },
}

impl CoreError {
    /// 把常见的网络认证失败从通用的命令失败中识别出来。
    pub(crate) fn classify_remote(self) -> Self {
        match self {
            CoreError::CommandFailed { stderr, .. }
                if [
                    "Authentication failed",
                    "could not read Username",
                    "could not read Password",
                    "terminal prompts disabled",
                    "Permission denied (publickey",
                    "HTTP Basic: Access denied",
                ]
                .iter()
                .any(|needle| stderr.contains(needle)) =>
            {
                CoreError::AuthenticationFailed { detail: stderr }
            }
            other => other,
        }
    }

    /// 按 `svn: E######` 错误码分类常见 SVN 错误，不依赖本地化文案。
    pub(crate) fn classify_svn(self) -> Self {
        match self {
            CoreError::CommandFailed { stderr, .. } => {
                if stderr.contains("E155004") {
                    CoreError::SvnWorkingCopyLocked { detail: stderr }
                } else if stderr.contains("E155011") || stderr.contains("E160028") {
                    CoreError::SvnOutOfDate { detail: stderr }
                } else if stderr.contains("E155015") {
                    CoreError::SvnConflict { detail: stderr }
                } else if stderr.contains("E170001") || stderr.contains("E215004") {
                    CoreError::SvnAuthRequired { detail: stderr }
                } else if stderr.contains("E230001") {
                    CoreError::SvnCertificate { detail: stderr }
                } else {
                    CoreError::CommandFailed {
                        command: "svn".into(),
                        exit_code: 1,
                        stderr,
                    }
                }
            }
            other => other,
        }
    }
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        CoreError::Io {
            detail: err.to_string(),
        }
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;
