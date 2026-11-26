using GitDeck.Common;
using GitDeck.Core;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace GitDeck.Vcs;

/// SVN 专属原生对话框：凭据输入、属性管理（svn:ignore / svn:needs-lock / svn:externals 等）、重定位与锁定说明。
public static class SvnDialogs
{
    /// 弹出 SVN 认证对话框，用户确认后写入内存会话凭据并返回 true。
    public static async Task<bool> PromptCredentialsAsync(XamlRoot root, string? detail = null)
    {
        var dialog = Dialogs.Create(root, L10n.Tr("svn.auth.title"));
        dialog.PrimaryButtonText = L10n.Tr("common.ok");
        dialog.CloseButtonText = L10n.Tr("common.cancel");

        var user = new TextBox { PlaceholderText = L10n.Tr("svn.auth.username"), MinWidth = 320 };
        var pass = new PasswordBox { PlaceholderText = L10n.Tr("svn.auth.password"), MinWidth = 320 };
        var panel = new StackPanel { Spacing = 8 };
        if (!string.IsNullOrWhiteSpace(detail))
        {
            panel.Children.Add(new TextBlock
            {
                Text = detail,
                TextWrapping = TextWrapping.Wrap,
                MaxWidth = 380,
                FontSize = 12,
                Opacity = 0.8,
            });
        }
        panel.Children.Add(user);
        panel.Children.Add(pass);
        dialog.Content = panel;

        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return false;
        var username = user.Text.Trim();
        if (username.Length == 0) return false;
        CoreApi.SetSvnCredentials(username, pass.Password);
        return true;
    }

    /// 弹出 SVN 属性管理对话框（查看、新增/修改、删除指定路径的 SVN 属性）。
    public static async Task ShowPropertiesAsync(XamlRoot root, Repository repository, string relativePath)
    {
        var title = string.IsNullOrEmpty(relativePath)
            ? L10n.Tr("svn.props.title.root")
            : L10n.Tr("svn.props.title", relativePath);
        var dialog = Dialogs.Create(root, title);
        dialog.CloseButtonText = L10n.Tr("common.close");

        var list = new ListView { Height = 220, SelectionMode = ListViewSelectionMode.Single };
        var nameBox = new TextBox { PlaceholderText = "svn:ignore / svn:needs-lock / svn:eol-style", MinWidth = 220 };
        var valueBox = new TextBox { PlaceholderText = L10n.Tr("svn.props.value"), AcceptsReturn = true, Height = 64, TextWrapping = TextWrapping.Wrap };
        var setBtn = new Button { Content = L10n.Tr("svn.props.set") };
        var delBtn = new Button { Content = L10n.Tr("svn.props.delete"), IsEnabled = false };
        var status = new TextBlock { FontSize = 12, TextWrapping = TextWrapping.Wrap };

        SvnProperty[] props = [];

        async Task ReloadAsync()
        {
            try
            {
                props = await Task.Run(() => repository.SvnProperties(relativePath));
                list.ItemsSource = props.Select(p => $"{p.Name} = {p.Value.Replace("\r\n", " ").Replace('\n', ' ')}").ToList();
                status.Text = "";
            }
            catch (CoreException ex)
            {
                status.Text = L10n.Message(ex);
            }
        }

        list.SelectionChanged += (_, _) =>
        {
            var idx = list.SelectedIndex;
            var valid = idx >= 0 && idx < props.Length;
            delBtn.IsEnabled = valid;
            if (valid)
            {
                nameBox.Text = props[idx].Name;
                valueBox.Text = props[idx].Value;
            }
        };

        setBtn.Click += async (_, _) =>
        {
            var name = nameBox.Text.Trim();
            if (name.Length == 0) return;
            try
            {
                await Task.Run(() => repository.SvnSetProperty(relativePath, name, valueBox.Text));
                await ReloadAsync();
            }
            catch (CoreException ex)
            {
                status.Text = L10n.Message(ex);
            }
        };

        delBtn.Click += async (_, _) =>
        {
            var idx = list.SelectedIndex;
            if (idx < 0 || idx >= props.Length) return;
            var name = props[idx].Name;
            try
            {
                await Task.Run(() => repository.SvnDeleteProperty(relativePath, name));
                nameBox.Text = "";
                valueBox.Text = "";
                await ReloadAsync();
            }
            catch (CoreException ex)
            {
                status.Text = L10n.Message(ex);
            }
        };

        var actions = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { setBtn, delBtn } };
        var panel = new StackPanel
        {
            Spacing = 8,
            MinWidth = 460,
            Children = { list, nameBox, valueBox, actions, status },
        };
        dialog.Content = panel;

        _ = ReloadAsync();
        await dialog.ShowAsync();
    }

    /// 弹出单行输入对话框（用于 Lock 说明、Switch URL、Relocate URL 等）。
    public static async Task<string?> PromptTextAsync(XamlRoot root, string title, string placeholder, string initial = "")
    {
        var dialog = Dialogs.Create(root, title);
        dialog.PrimaryButtonText = L10n.Tr("common.ok");
        dialog.CloseButtonText = L10n.Tr("common.cancel");
        var box = new TextBox { PlaceholderText = placeholder, Text = initial, MinWidth = 380 };
        dialog.Content = box;
        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return null;
        return box.Text.Trim();
    }
}
