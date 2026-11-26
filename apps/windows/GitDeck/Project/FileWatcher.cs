using GitDeck.Core;
using Microsoft.UI.Dispatching;

namespace GitDeck.Project;

/// 监听项目目录的文件变化，合并短时间内的多次变化后在界面线程回调（与 mac 端 FileWatcher 一致）。
///
/// 对应 IDEA 的 VFS 刷新：外部修改文件、命令行执行 git 后自动刷新状态。
/// `.git` 中与状态无关的变化（对象库、reflog、锁文件、GitDeck 自己的数据）以及被 `.gitignore` 忽略的目录会被过滤，
/// 同时按变化路径分级返回 <see cref="RefreshScope"/>，避免工作区改一个文件就重查全部分支/标签/储藏。
public sealed class FileWatcher : IDisposable
{
    private static readonly string[] IgnoredGitPrefixes = ["objects/", "logs/", "gitdeck/", "worktrees/", "modules/"];
    private static readonly TimeSpan Window = TimeSpan.FromMilliseconds(500);

    private readonly string _root;
    private readonly Action<IReadOnlyCollection<string>, RefreshScope> _onChange;
    private readonly Func<string[], string[]>? _checkIgnored;
    private readonly DispatcherQueue _dispatcher = DispatcherQueue.GetForCurrentThread();
    private readonly HashSet<string> _pending = new(StringComparer.OrdinalIgnoreCase);
    private readonly Dictionary<string, bool> _ignoredCache = new(StringComparer.OrdinalIgnoreCase);
    private readonly Lock _lock = new();
    private FileSystemWatcher? _watcher;
    private bool _flushScheduled;

    public FileWatcher(
        string root,
        Action<IReadOnlyCollection<string>, RefreshScope> onChange,
        Func<string[], string[]>? checkIgnored = null)
    {
        _root = Path.TrimEndingDirectorySeparator(Path.GetFullPath(root));
        _onChange = onChange;
        _checkIgnored = checkIgnored;
    }

    public void Start()
    {
        if (_watcher is not null) return;
        _watcher = new FileSystemWatcher(_root)
        {
            IncludeSubdirectories = true,
            NotifyFilter = NotifyFilters.FileName | NotifyFilters.DirectoryName | NotifyFilters.LastWrite | NotifyFilters.Size,
            InternalBufferSize = 64 * 1024,
        };
        _watcher.Changed += (_, e) => Received(e.FullPath);
        _watcher.Created += (_, e) => Received(e.FullPath);
        _watcher.Deleted += (_, e) => Received(e.FullPath);
        _watcher.Renamed += (_, e) =>
        {
            Received(e.OldFullPath);
            Received(e.FullPath);
        };
        // 缓冲区溢出时无法知道具体文件，按整个项目变化处理。
        _watcher.Error += (_, _) => Received(_root);
        _watcher.EnableRaisingEvents = true;
    }

    public void Dispose()
    {
        _watcher?.Dispose();
        _watcher = null;
    }

    /// 在线程池线程上调用。
    private void Received(string path)
    {
        var relative = Path.GetRelativePath(_root, path).Replace('\\', '/');
        if (!IsRelevant(relative)) return;

        // `.gitignore` 变化时清空忽略缓存，确保新规则立即生效。
        if (relative.EndsWith(".gitignore", StringComparison.OrdinalIgnoreCase)
            || relative.Equals(".git/info/exclude", StringComparison.OrdinalIgnoreCase))
        {
            lock (_lock) _ignoredCache.Clear();
        }
        else if (!relative.StartsWith(".git/", StringComparison.OrdinalIgnoreCase) && relative != ".")
        {
            // 对常见构建产物目录按顶层目录缓存忽略判定，避免编译期间持续触发刷新。
            var slash = relative.IndexOf('/');
            if (slash > 0)
            {
                var topDir = relative[..slash];
                if (IsIgnoredCached(topDir)) return;
            }
        }

        lock (_lock)
        {
            _pending.Add(path);
            if (_flushScheduled) return;
            _flushScheduled = true;
        }
        // 构建等大量写文件时，每 0.5 秒最多回调一次。
        Task.Delay(Window).ContinueWith(_ => _dispatcher.TryEnqueue(Flush), TaskScheduler.Default);
    }

    private bool IsIgnoredCached(string topDir)
    {
        if (_checkIgnored is null) return false;
        lock (_lock)
        {
            if (_ignoredCache.TryGetValue(topDir, out var cached)) return cached;
        }
        var probe = topDir + "/";
        bool ignored;
        try
        {
            var matched = _checkIgnored([topDir, probe]);
            ignored = matched.Length > 0;
        }
        catch
        {
            ignored = false;
        }
        lock (_lock)
        {
            _ignoredCache[topDir] = ignored;
        }
        return ignored;
    }

    private void Flush()
    {
        string[] changed;
        lock (_lock)
        {
            changed = [.. _pending];
            _pending.Clear();
            _flushScheduled = false;
        }
        if (_watcher is not null && changed.Length > 0)
        {
            _onChange(changed, ClassifyScope(changed));
        }
    }

    private RefreshScope ClassifyScope(string[] paths)
    {
        var scope = RefreshScope.StatusOnly;
        foreach (var path in paths)
        {
            var relative = Path.GetRelativePath(_root, path).Replace('\\', '/');
            if (relative == ".") return RefreshScope.All;
            if (!relative.StartsWith(".git/", StringComparison.OrdinalIgnoreCase)) continue;
            var inner = relative[5..];
            if (inner.Equals("refs/stash", StringComparison.OrdinalIgnoreCase))
            {
                return RefreshScope.All;
            }
            if (inner.Equals("HEAD", StringComparison.OrdinalIgnoreCase)
                || inner.Equals("packed-refs", StringComparison.OrdinalIgnoreCase)
                || inner.StartsWith("refs/", StringComparison.OrdinalIgnoreCase)
                || inner.Equals("MERGE_HEAD", StringComparison.OrdinalIgnoreCase)
                || inner.Equals("CHERRY_PICK_HEAD", StringComparison.OrdinalIgnoreCase)
                || inner.Equals("REVERT_HEAD", StringComparison.OrdinalIgnoreCase)
                || inner.StartsWith("rebase-", StringComparison.OrdinalIgnoreCase))
            {
                scope = RefreshScope.StatusAndRefs;
            }
        }
        return scope;
    }

    private static bool IsRelevant(string relative)
    {
        if (relative.StartsWith(".svn/", StringComparison.OrdinalIgnoreCase))
        {
            var svnInner = relative[5..];
            // SVN 仅关注工作副本数据库变化，忽略 pristine 缓存与临时文件。
            return svnInner.Equals("wc.db", StringComparison.OrdinalIgnoreCase)
                || svnInner.Equals("wc.db-journal", StringComparison.OrdinalIgnoreCase);
        }
        if (relative.Equals(".svn", StringComparison.OrdinalIgnoreCase)) return false;
        if (!relative.StartsWith(".git/", StringComparison.OrdinalIgnoreCase)) return relative != ".git";
        var inner = relative[5..];
        if (inner.EndsWith(".lock", StringComparison.OrdinalIgnoreCase)) return false;
        return !IgnoredGitPrefixes.Any(prefix => inner.StartsWith(prefix, StringComparison.OrdinalIgnoreCase));
    }
}
