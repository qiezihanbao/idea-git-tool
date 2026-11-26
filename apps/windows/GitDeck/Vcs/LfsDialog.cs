using GitDeck.Common;
using GitDeck.Core;
using GitDeck.Project;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace GitDeck.Vcs;

/// Git LFS 管理对话框：查看 LFS 状态与追踪规则、拉取/获取 LFS 大文件、管理 LFS 文件锁。
public static class LfsDialog
{
    public static async Task ShowAsync(XamlRoot root, ProjectModel model)
    {
        var dialog = Dialogs.Create(root, L10n.Tr("lfs.title"));
        dialog.CloseButtonText = L10n.Tr("common.close");

        var summary = new TextBlock { TextWrapping = TextWrapping.Wrap, FontSize = 12 };
        var filesList = new ListView { Height = 160, SelectionMode = ListViewSelectionMode.Single };
        var locksList = new ListView { Height = 110, SelectionMode = ListViewSelectionMode.Single };
        var patternBox = new TextBox { PlaceholderText = "*.psd / *.bin / assets/**", MinWidth = 240 };
        var trackBtn = new Button { Content = L10n.Tr("lfs.track") };
        var untrackBtn = new Button { Content = L10n.Tr("lfs.untrack") };
        var pullBtn = new Button { Content = L10n.Tr("lfs.pull") };
        var fetchBtn = new Button { Content = L10n.Tr("lfs.fetch") };
        var lockBtn = new Button { Content = L10n.Tr("svn.action.lock"), IsEnabled = false };
        var unlockBtn = new Button { Content = L10n.Tr("svn.action.unlock"), IsEnabled = false };
        var status = new TextBlock { FontSize = 12, TextWrapping = TextWrapping.Wrap };

        LfsFile[] files = [];
        LfsLock[] locks = [];

        async Task ReloadAsync()
        {
            try
            {
                var st = await Task.Run(() => model.Repository.LfsStatus());
                summary.Text = !st.Installed
                    ? L10n.Tr("lfs.notInstalled")
                    : L10n.Tr("lfs.summary", st.Version ?? "-", st.TrackedPatterns.Length == 0 ? "-" : string.Join(", ", st.TrackedPatterns));
                trackBtn.IsEnabled = untrackBtn.IsEnabled = pullBtn.IsEnabled = fetchBtn.IsEnabled = st.Installed;
                if (st.Installed)
                {
                    files = await Task.Run(() => model.Repository.LfsFiles());
                    filesList.ItemsSource = files.Select(f => $"{(f.Downloaded ? "●" : "○")} {f.Path}").ToList();
                    try
                    {
                        locks = await Task.Run(() => model.Repository.LfsLocks());
                        locksList.ItemsSource = locks.Select(l => $"{l.Path}  ({l.Owner})").ToList();
                    }
                    catch (CoreException)
                    {
                        locks = [];
                        locksList.ItemsSource = Array.Empty<string>();
                    }
                }
            }
            catch (CoreException ex)
            {
                status.Text = L10n.Message(ex);
            }
        }

        filesList.SelectionChanged += (_, _) => lockBtn.IsEnabled = filesList.SelectedIndex >= 0 && filesList.SelectedIndex < files.Length;
        locksList.SelectionChanged += (_, _) => unlockBtn.IsEnabled = locksList.SelectedIndex >= 0 && locksList.SelectedIndex < locks.Length;

        async Task RunActionAsync(string busy, Action work)
        {
            status.Text = busy;
            try
            {
                await Task.Run(work);
                status.Text = L10n.Tr("lfs.done");
                model.Refresh();
                await ReloadAsync();
            }
            catch (CoreException ex)
            {
                status.Text = L10n.Message(ex);
            }
        }

        trackBtn.Click += async (_, _) =>
        {
            var pat = patternBox.Text.Trim();
            if (pat.Length > 0) await RunActionAsync(L10n.Tr("lfs.running"), () => model.Repository.LfsTrack(pat));
        };
        untrackBtn.Click += async (_, _) =>
        {
            var pat = patternBox.Text.Trim();
            if (pat.Length > 0) await RunActionAsync(L10n.Tr("lfs.running"), () => model.Repository.LfsUntrack(pat));
        };
        pullBtn.Click += async (_, _) => await RunActionAsync(L10n.Tr("lfs.running"), () => _ = model.Repository.LfsPull());
        fetchBtn.Click += async (_, _) => await RunActionAsync(L10n.Tr("lfs.running"), () => _ = model.Repository.LfsFetch());
        lockBtn.Click += async (_, _) =>
        {
            if (filesList.SelectedIndex >= 0 && filesList.SelectedIndex < files.Length)
                await RunActionAsync(L10n.Tr("lfs.running"), () => model.Repository.LfsLock(files[filesList.SelectedIndex].Path));
        };
        unlockBtn.Click += async (_, _) =>
        {
            if (locksList.SelectedIndex >= 0 && locksList.SelectedIndex < locks.Length)
                await RunActionAsync(L10n.Tr("lfs.running"), () => model.Repository.LfsUnlock(locks[locksList.SelectedIndex].Path, force: false));
        };

        var panel = new StackPanel
        {
            Spacing = 8,
            MinWidth = 480,
            Children =
            {
                summary,
                new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6, Children = { patternBox, trackBtn, untrackBtn } },
                new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6, Children = { pullBtn, fetchBtn, lockBtn, unlockBtn } },
                new TextBlock { Text = L10n.Tr("lfs.files"), FontSize = 12, Opacity = 0.8 },
                filesList,
                new TextBlock { Text = L10n.Tr("lfs.locks"), FontSize = 12, Opacity = 0.8 },
                locksList,
                status,
            },
        };
        dialog.Content = panel;
        _ = ReloadAsync();
        await dialog.ShowAsync();
    }
}
