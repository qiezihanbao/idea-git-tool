using GitDeck.Common;
using GitDeck.Core;
using GitDeck.Project;
using Microsoft.UI.Xaml;

namespace GitDeck.Vcs;

/// SVN 工作副本操作控制器：封装更新、检查远程状态、Cleanup、加锁/解锁、切换、重定位与属性管理，
/// 内置认证失败自动弹框重试与工作副本锁定时一键 Cleanup 提示。
public sealed class SvnOperations
{
    private readonly ProjectModel _model;
    private readonly Func<XamlRoot> _root;

    public SvnOperations(ProjectModel model, Func<XamlRoot> root)
    {
        _model = model;
        _root = root;
    }

    public Task UpdateAsync() => RunAsync(
        L10n.Tr("svn.op.updating"),
        () => _model.Repository.SvnUpdate(),
        output => _model.Post(string.IsNullOrWhiteSpace(output) ? L10n.Tr("svn.op.updated") : output.Split('\n').Last().Trim()),
        RefreshScope.StatusAndRefs);

    public Task CheckRemoteStatusAsync() => RunAsync(
        L10n.Tr("svn.op.checkingRemote"),
        () => _model.Repository.SvnCheckRemoteStatus(),
        st => _model.Post(L10n.Tr("svn.op.remoteChecked", st.Branch.Behind)),
        RefreshScope.StatusOnly);

    public Task CleanupAsync() => RunAsync(
        L10n.Tr("svn.op.cleaning"),
        () =>
        {
            _model.Repository.SvnCleanup();
            return true;
        },
        _ => _model.Post(L10n.Tr("svn.op.cleaned")),
        RefreshScope.StatusOnly);

    public async Task LockAsync(IReadOnlyList<string> paths, bool steal = false)
    {
        if (paths.Count == 0) return;
        var message = await SvnDialogs.PromptTextAsync(_root(), L10n.Tr("svn.lock.title"), L10n.Tr("svn.lock.messagePlaceholder"));
        if (message is null) return;
        await RunAsync(
            L10n.Tr("svn.op.locking"),
            () =>
            {
                _model.Repository.SvnLock([.. paths], message.Length == 0 ? null : message, steal);
                return true;
            },
            _ => _model.Post(L10n.Tr("svn.op.locked", paths.Count)),
            RefreshScope.StatusOnly);
    }

    public Task UnlockAsync(IReadOnlyList<string> paths, bool force = false)
    {
        if (paths.Count == 0) return Task.CompletedTask;
        return RunAsync(
            L10n.Tr("svn.op.unlocking"),
            () =>
            {
                _model.Repository.SvnUnlock([.. paths], force);
                return true;
            },
            _ => _model.Post(L10n.Tr("svn.op.unlocked", paths.Count)),
            RefreshScope.StatusOnly);
    }

    public async Task SwitchAsync()
    {
        var target = await SvnDialogs.PromptTextAsync(_root(), L10n.Tr("svn.switch.title"), "^/branches/feature", _model.Status.Branch.Upstream ?? "");
        if (string.IsNullOrWhiteSpace(target)) return;
        await RunAsync(
            L10n.Tr("svn.op.switching"),
            () =>
            {
                _model.Repository.SvnSwitch(target);
                return true;
            },
            _ => _model.Post(L10n.Tr("svn.op.switched", target)),
            RefreshScope.StatusAndRefs);
    }

    public async Task RelocateAsync()
    {
        var newUrl = await SvnDialogs.PromptTextAsync(_root(), L10n.Tr("svn.relocate.title"), "https://svn.example.com/repo/trunk", _model.Status.Branch.Upstream ?? "");
        if (string.IsNullOrWhiteSpace(newUrl)) return;
        await RunAsync(
            L10n.Tr("svn.op.relocating"),
            () =>
            {
                _model.Repository.SvnRelocate(newUrl);
                return true;
            },
            _ => _model.Post(L10n.Tr("svn.op.relocated")),
            RefreshScope.StatusAndRefs);
    }

    public Task ShowPropertiesAsync(string relativePath) =>
        SvnDialogs.ShowPropertiesAsync(_root(), _model.Repository, relativePath);

    private async Task RunAsync<T>(string busyMessage, Func<T> work, Action<T> onSuccess, RefreshScope refreshScope)
    {
        _model.Post(busyMessage);
        for (var attempt = 0; attempt < 2; attempt++)
        {
            try
            {
                var result = await Task.Run(work);
                onSuccess(result);
                _model.Refresh(refreshScope);
                return;
            }
            catch (CoreException.SvnAuthRequired auth) when (attempt == 0)
            {
                if (!await SvnDialogs.PromptCredentialsAsync(_root(), auth.detail))
                {
                    _model.Post(L10n.Message(auth), isError: true);
                    return;
                }
            }
            catch (CoreException.SvnWorkingCopyLocked locked)
            {
                _model.Post(L10n.Message(locked), isError: true);
                var dialog = Dialogs.Create(_root(), L10n.Tr("svn.cleanup.prompt.title"));
                dialog.Content = new Microsoft.UI.Xaml.Controls.TextBlock
                {
                    Text = L10n.Message(locked),
                    TextWrapping = TextWrapping.Wrap,
                };
                dialog.PrimaryButtonText = L10n.Tr("svn.action.cleanup");
                dialog.CloseButtonText = L10n.Tr("common.cancel");
                if (await dialog.ShowAsync() == Microsoft.UI.Xaml.Controls.ContentDialogResult.Primary)
                {
                    await CleanupAsync();
                }
                return;
            }
            catch (CoreException ex)
            {
                _model.Post(L10n.Message(ex), isError: true);
                await Dialogs.ShowError(_root(), ex);
                return;
            }
        }
    }
}
