using GitDeck.Common;
using GitDeck.Core;
using Microsoft.UI.Dispatching;

namespace GitDeck.Project;

/// 一个项目窗口对应的仓库状态（与 mac 端 ProjectModel 一致）。
/// 所有 git 调用在后台线程执行，结果回到界面线程后触发 <see cref="Changed"/>。
public sealed class ProjectModel
{
    private readonly DispatcherQueue _dispatcher = DispatcherQueue.GetForCurrentThread();
    private RefreshScope? _pendingScope;

    public ProjectModel(Repository repository)
    {
        Repository = repository;
        Kind = repository.Kind();
        Capabilities = repository.Capabilities();
        RootPath = Path.GetFullPath(repository.Root());
    }

    public event Action? Changed;

    public Repository Repository { get; }

    public VcsKind Kind { get; }

    public VcsCapabilities Capabilities { get; }

    public string RootPath { get; }

    public string ProjectName => Path.GetFileName(Path.TrimEndingDirectorySeparator(RootPath));

    public RepoStatus Status { get; private set; } =
        new(new BranchStatus(null, null, null, 0, 0), [], RepositoryState.Normal);

    public BranchRef[] Branches { get; private set; } = [];

    public TagInfo[] Tags { get; private set; } = [];

    public StashEntry[] Stashes { get; private set; } = [];

    /// 引用或 HEAD 发生变化时改变，用于判断 Log 是否需要重新加载。
    public string RefsSignature =>
        string.Join("\n", new[] { Status.Branch.Oid ?? "", Status.Branch.Head ?? "" }
            .Concat(Branches.Select(b => b.FullRef + "=" + b.Target))
            .Concat(Tags.Select(t => "tag:" + t.Name + "=" + t.Target)));

    /// 相对路径 → 变更，供 Project 树着色。
    public IReadOnlyDictionary<string, FileChange> ChangesByPath { get; private set; } = new Dictionary<string, FileChange>();

    public bool IsRefreshing { get; private set; }

    /// 已完成的状态刷新次数，用来把一次操作和它结束之后的那次刷新对应起来。
    public ulong RefreshGeneration { get; private set; }

    /// 下一次调用 <see cref="Refresh"/> 完成时的代数。若当前正在刷新，则会在结束后再补刷一次，返回的是那次补刷的代数。
    public ulong NextRefreshGeneration() =>
        RefreshGeneration + (IsRefreshing || _pendingScope is not null ? 2UL : 1UL);

    public string? LastError { get; private set; }

    /// 最近一条通知（例如操作结果），显示在状态栏，对应 IDEA 的事件通知。
    public (string Text, bool IsError)? Notification { get; private set; }

    /// 当前分支显示名：分离 HEAD 时显示短提交号，与 IDEA 一致。
    public string CurrentBranchTitle =>
        Status.Branch.Head ?? (Status.Branch.Oid is { } oid ? oid[..Math.Min(8, oid.Length)] : L10n.Tr("vcs.noBranch"));

    /// VCS 分支组件标题：分支名 + 进行中的操作（SVN 显示分支路径与工作副本修订号）。
    public string BranchWidgetTitle
    {
        get
        {
            if (Kind == VcsKind.Svn)
            {
                var rev = Status.Branch.Oid;
                return string.IsNullOrEmpty(rev) ? $"SVN · {CurrentBranchTitle}" : $"SVN · {CurrentBranchTitle} @ {rev}";
            }
            var parts = new List<string> { CurrentBranchTitle };
            switch (Status.State)
            {
                case RepositoryState.Merging: parts.Add(L10n.Tr("vcs.state.merging")); break;
                case RepositoryState.Rebasing: parts.Add(L10n.Tr("vcs.state.rebasing")); break;
                case RepositoryState.CherryPicking: parts.Add(L10n.Tr("vcs.state.cherryPicking")); break;
                case RepositoryState.Reverting: parts.Add(L10n.Tr("vcs.state.reverting")); break;
            }
            return string.Join(" ", parts);
        }
    }

    public void Post(string text, bool isError = false)
    {
        Notification = (text, isError);
        Changed?.Invoke();
    }

    /// 全量刷新状态与引用（无参重载，便于作为 Action 委托传递）。
    public void Refresh() => Refresh(RefreshScope.All);

    /// 按范围并发刷新状态与引用。刷新进行中再次调用时，会合并范围并在结束后补刷一次。
    public void Refresh(RefreshScope scope)
    {
        if (IsRefreshing)
        {
            _pendingScope = _pendingScope is { } prev ? MergeScope(prev, scope) : scope;
            return;
        }
        IsRefreshing = true;
        Changed?.Invoke();
        var repository = Repository;
        Task.Run(() => repository.RefreshSnapshot(scope)).ContinueWith(task =>
        {
            _dispatcher.TryEnqueue(() =>
            {
                if (task.Exception?.InnerException is { } error)
                {
                    LastError = L10n.Message(error);
                }
                else
                {
                    var snapshot = task.Result;
                    Status = snapshot.Status;
                    if (snapshot.Branches is { } branches) Branches = branches;
                    if (snapshot.Tags is { } tags) Tags = tags;
                    if (snapshot.Stashes is { } stashes) Stashes = stashes;
                    ChangesByPath = Status.Changes.GroupBy(c => c.Path).ToDictionary(g => g.Key, g => g.First());
                    LastError = null;
                }
                IsRefreshing = false;
                RefreshGeneration++;
                Changed?.Invoke();
                if (_pendingScope is { } nextScope)
                {
                    _pendingScope = null;
                    Refresh(nextScope);
                }
            });
        }, TaskScheduler.Default);
    }

    private static RefreshScope MergeScope(RefreshScope a, RefreshScope b) =>
        a == RefreshScope.All || b == RefreshScope.All ? RefreshScope.All
        : a == RefreshScope.StatusAndRefs || b == RefreshScope.StatusAndRefs ? RefreshScope.StatusAndRefs
        : RefreshScope.StatusOnly;
}
