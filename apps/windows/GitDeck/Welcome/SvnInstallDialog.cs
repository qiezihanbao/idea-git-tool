using GitDeck.Common;
using GitDeck.Core;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.System;

namespace GitDeck.Welcome;

/// 本机未安装 SVN CLI 时弹出的按需安装 / 下载引导对话框（见 docs/DECISIONS.md 第 20 项）。
public static class SvnInstallDialog
{
    /// 询问用户是否按需临时安装 SVN；若安装成功返回 true，调用方可重试打开/检出 SVN 仓库。
    public static async Task<bool> PromptAndInstallAsync(XamlRoot root)
    {
        var plan = CoreApi.SvnInstallPlan();
        var dialog = Dialogs.Create(root, L10n.Tr("svn.install.title"));

        var content = new StackPanel { Spacing = 8, MaxWidth = 440 };
        content.Children.Add(new TextBlock
        {
            Text = L10n.Tr("svn.install.message"),
            TextWrapping = TextWrapping.Wrap,
        });
        if (plan.CanAutoInstall && plan.CommandPreview is { } cmd)
        {
            content.Children.Add(new TextBlock
            {
                Text = cmd,
                FontFamily = new Microsoft.UI.Xaml.Media.FontFamily("Consolas"),
                FontSize = 12,
                TextWrapping = TextWrapping.Wrap,
                IsTextSelectionEnabled = true,
            });
            dialog.PrimaryButtonText = L10n.Tr("svn.install.auto", plan.PackageManager ?? "");
            dialog.SecondaryButtonText = L10n.Tr("svn.install.download");
        }
        else
        {
            dialog.PrimaryButtonText = L10n.Tr("svn.install.download");
        }
        dialog.CloseButtonText = L10n.Tr("common.cancel");
        dialog.Content = content;

        var result = await dialog.ShowAsync();
        if (result == ContentDialogResult.None) return false;

        var shouldDownload = (!plan.CanAutoInstall && result == ContentDialogResult.Primary)
            || (plan.CanAutoInstall && result == ContentDialogResult.Secondary);
        if (shouldDownload)
        {
            if (Uri.TryCreate(plan.DownloadUrl, UriKind.Absolute, out var uri))
            {
                _ = Launcher.LaunchUriAsync(uri);
            }
            return false;
        }

        // 执行按需临时安装并显示进度。
        var progress = Dialogs.Create(root, L10n.Tr("svn.install.title"));
        progress.Content = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 12,
            Children =
            {
                new ProgressRing { IsActive = true, Width = 20, Height = 20 },
                new TextBlock { Text = L10n.Tr("svn.install.running"), VerticalAlignment = VerticalAlignment.Center },
            },
        };
        var showTask = progress.ShowAsync();
        try
        {
            await Task.Run(CoreApi.InstallSvnCli);
            progress.Hide();
            await showTask;
            return true;
        }
        catch (Exception ex)
        {
            progress.Hide();
            await showTask;
            var err = Dialogs.Create(root, L10n.Tr("svn.install.title"));
            err.Content = new TextBlock { Text = L10n.Message(ex), TextWrapping = TextWrapping.Wrap };
            err.CloseButtonText = L10n.Tr("common.ok");
            await err.ShowAsync();
            return false;
        }
    }
}
