using GitDeck.Common;
using GitDeck.Core;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Documents;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Windows.System;
using Windows.UI;
using Windows.UI.Text;

namespace GitDeck.Editor;

/// 原生 WinUI 3 Markdown 预览视图（不引入 WebView）。
/// 由 Rust 核心 `CoreApi.RenderMarkdown` 解析为结构化 IR，复用 `SyntaxTheme` 与编辑器字体渲染。
public sealed class MarkdownPreviewView : Grid
{
    private readonly Microsoft.UI.Dispatching.DispatcherQueue _dispatcher =
        Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread();

    private readonly ScrollViewer _scroll = new()
    {
        VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
        HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled,
    };

    private readonly StackPanel _body = new()
    {
        Spacing = 10,
        Padding = new Thickness(24, 18, 24, 32),
        MaxWidth = 920,
        HorizontalAlignment = HorizontalAlignment.Stretch,
    };

    private readonly List<(uint SourceLine, FrameworkElement Element)> _blockAnchors = [];
    private readonly Dictionary<string, FrameworkElement> _headingAnchors = new(StringComparer.OrdinalIgnoreCase);

    private string? _lastMarkdown;
    private string? _baseDir;
    private MdDocument? _lastDocument;
    private CancellationTokenSource? _renderCancel;

    public MarkdownPreviewView()
    {
        Themed.Background(this, "EditorBackgroundBrush");
        _scroll.Content = _body;
        Children.Add(_scroll);
        ActualThemeChanged += (_, _) => Rebuild();
        Loaded += (_, _) =>
        {
            EditorSettings.Changed -= Rebuild;
            EditorSettings.Changed += Rebuild;
            if (_lastDocument is not null) Rebuild();
            else if (_lastMarkdown is not null) Update(_lastMarkdown, _baseDir, TimeSpan.Zero);
        };
        Unloaded += (_, _) =>
        {
            _renderCancel?.Cancel();
            EditorSettings.Changed -= Rebuild;
        };
    }

    /// 点击相对路径的 `.md` 链接时触发（参数为解析后的完整文件路径）。
    public event Action<string>? OpenFile;

    /// 异步解析并渲染 Markdown（带去抖，避免输入时频繁重建视觉树）。
    public void Update(string markdown, string? baseDir, TimeSpan delay)
    {
        _lastMarkdown = markdown;
        _baseDir = baseDir;
        _renderCancel?.Cancel();
        var cancel = _renderCancel = new CancellationTokenSource();
        var options = new MdOptions(HighlightCode: true, SpanEncoding: SpanEncoding.Utf16, MaxBlocks: 0);
        _ = Task.Run(async () =>
        {
            try
            {
                if (delay > TimeSpan.Zero) await Task.Delay(delay, cancel.Token);
                var doc = CoreApi.RenderMarkdown(markdown, options);
                _dispatcher.TryEnqueue(() =>
                {
                    if (cancel.IsCancellationRequested) return;
                    _lastDocument = doc;
                    Rebuild();
                });
            }
            catch (OperationCanceledException)
            {
            }
            catch (Exception ex)
            {
                _dispatcher.TryEnqueue(() =>
                {
                    if (cancel.IsCancellationRequested) return;
                    _body.Children.Clear();
                    _body.Children.Add(new TextBlock
                    {
                        Text = ex.Message,
                        TextWrapping = TextWrapping.Wrap,
                        Foreground = new SolidColorBrush(SyntaxTheme.Rgb(0xCC4444u)),
                    });
                });
            }
        });
    }

    /// 滚动到最接近指定源码行号（0-based）的块（用于 Split 分屏同步）。
    public void ScrollToLine(int sourceLine)
    {
        if (_blockAnchors.Count == 0) return;
        FrameworkElement? target = null;
        foreach (var (line, element) in _blockAnchors)
        {
            if (line <= sourceLine) target = element;
            else break;
        }
        target ??= _blockAnchors[0].Element;
        ScrollToElement(target);
    }

    private void ScrollToElement(FrameworkElement element)
    {
        try
        {
            var transform = element.TransformToVisual(_body);
            var point = transform.TransformPoint(new Windows.Foundation.Point(0, 0));
            _scroll.ChangeView(null, Math.Max(0, point.Y - 12), null, disableAnimation: false);
        }
        catch
        {
        }
    }

    private void Rebuild()
    {
        _body.Children.Clear();
        _blockAnchors.Clear();
        _headingAnchors.Clear();
        if (_lastDocument is not { } doc) return;
        var dark = ActualTheme == ElementTheme.Dark;
        foreach (var block in doc.Blocks)
        {
            var element = BuildBlock(block, dark);
            _body.Children.Add(element);
            if (SourceLineOf(block) is { } line)
            {
                _blockAnchors.Add((line, element));
            }
            if (block is MdBlock.Heading heading && !_headingAnchors.ContainsKey(heading.Anchor))
            {
                _headingAnchors[heading.Anchor] = element;
            }
        }
        if (doc.Truncated)
        {
            _body.Children.Add(new Border
            {
                Padding = new Thickness(10, 6, 10, 6),
                CornerRadius = new CornerRadius(4),
                Background = new SolidColorBrush(CodeSurface(dark)),
                Child = new TextBlock
                {
                    Text = L10n.Tr("editor.markdown.truncated"),
                    FontSize = 12,
                    Foreground = new SolidColorBrush(MutedColor(dark)),
                },
            });
        }
    }

    private FrameworkElement BuildBlock(MdBlock block, bool dark) => block switch
    {
        MdBlock.Heading h => BuildHeading(h, dark),
        MdBlock.Paragraph p => BuildParagraph(p.Inlines, dark, fontSize: 14),
        MdBlock.CodeBlock c => BuildCodeBlock(c, dark),
        MdBlock.List l => BuildList(l, dark),
        MdBlock.Quote q => BuildQuote(q, dark),
        MdBlock.Table t => BuildTable(t, dark),
        MdBlock.Rule => new Border
        {
            Height = 1,
            Margin = new Thickness(0, 6, 0, 6),
            Background = new SolidColorBrush(BorderColor(dark)),
        },
        MdBlock.Html html => BuildRawHtml(html.Raw, dark),
        MdBlock.Image img => BuildImage(img.Src, img.Alt, dark),
        _ => new Grid(),
    };

    private FrameworkElement BuildHeading(MdBlock.Heading h, bool dark)
    {
        var size = h.Level switch
        {
            1 => 26.0,
            2 => 21.0,
            3 => 17.5,
            4 => 15.5,
            5 => 14.0,
            _ => 13.0,
        };
        var rtb = BuildParagraph(h.Inlines, dark, fontSize: size, weight: FontWeights.SemiBold);
        if (h.Level <= 2)
        {
            return new StackPanel
            {
                Spacing = 6,
                Margin = new Thickness(0, h.Level == 1 ? 4 : 10, 0, 2),
                Children =
                {
                    rtb,
                    new Border { Height = 1, Background = new SolidColorBrush(BorderColor(dark)) },
                },
            };
        }
        rtb.Margin = new Thickness(0, 6, 0, 0);
        return rtb;
    }

    private RichTextBlock BuildParagraph(
        IReadOnlyList<MdInline> inlines,
        bool dark,
        double fontSize,
        FontWeight? weight = null)
    {
        var rtb = new RichTextBlock
        {
            IsTextSelectionEnabled = true,
            TextWrapping = TextWrapping.Wrap,
            FontSize = fontSize,
            LineHeight = Math.Round(fontSize * 1.55),
            Foreground = new SolidColorBrush(SyntaxTheme.Text(dark)),
        };
        if (weight is { } w) rtb.FontWeight = w;
        var paragraph = new Paragraph();
        AppendInlines(paragraph.Inlines, inlines, dark, fontSize);
        rtb.Blocks.Add(paragraph);
        return rtb;
    }

    private void AppendInlines(InlineCollection target, IReadOnlyList<MdInline> inlines, bool dark, double fontSize)
    {
        foreach (var node in inlines)
        {
            switch (node)
            {
                case MdInline.Text t:
                    target.Add(new Run { Text = t.Value });
                    break;
                case MdInline.Code c:
                    target.Add(new Run
                    {
                        Text = $" {c.Value} ",
                        FontFamily = new FontFamily(EditorSettings.FontFamily),
                        FontSize = Math.Max(11, fontSize - 1),
                        Foreground = new SolidColorBrush(SyntaxTheme.Token(TokenKind.String, dark)),
                    });
                    break;
                case MdInline.Emph e:
                {
                    var italic = new Italic();
                    AppendInlines(italic.Inlines, e.Children, dark, fontSize);
                    target.Add(italic);
                    break;
                }
                case MdInline.Strong s:
                {
                    var bold = new Bold();
                    AppendInlines(bold.Inlines, s.Children, dark, fontSize);
                    target.Add(bold);
                    break;
                }
                case MdInline.Strike st:
                {
                    var span = new Span { TextDecorations = TextDecorations.Strikethrough };
                    AppendInlines(span.Inlines, st.Children, dark, fontSize);
                    target.Add(span);
                    break;
                }
                case MdInline.Link l:
                {
                    var link = new Hyperlink();
                    AppendInlines(link.Inlines, l.Children, dark, fontSize);
                    var url = l.Url;
                    link.Click += (_, _) => HandleLink(url);
                    target.Add(link);
                    break;
                }
                case MdInline.Image img:
                    target.Add(new Run
                    {
                        Text = string.IsNullOrEmpty(img.Alt) ? $"[{img.Src}]" : $"[{img.Alt}]",
                        Foreground = new SolidColorBrush(MutedColor(dark)),
                    });
                    break;
                case MdInline.LineBreak lb:
                    if (lb.Hard) target.Add(new LineBreak());
                    else target.Add(new Run { Text = " " });
                    break;
            }
        }
    }

    private FrameworkElement BuildCodeBlock(MdBlock.CodeBlock code, bool dark)
    {
        var panel = new StackPanel { Spacing = 4 };
        if (!string.IsNullOrWhiteSpace(code.Language))
        {
            panel.Children.Add(new TextBlock
            {
                Text = code.Language,
                FontSize = 11,
                Foreground = new SolidColorBrush(MutedColor(dark)),
            });
        }
        var rtb = new RichTextBlock
        {
            IsTextSelectionEnabled = true,
            FontFamily = new FontFamily(EditorSettings.FontFamily),
            FontSize = Math.Max(12, EditorSettings.FontSize - 1),
            TextWrapping = TextWrapping.NoWrap,
            Foreground = new SolidColorBrush(SyntaxTheme.Text(dark)),
        };
        var paragraph = new Paragraph();
        var text = code.Text.TrimEnd('\r', '\n');
        var pos = 0;
        foreach (var span in code.Spans)
        {
            var start = (int)span.Start;
            var end = Math.Min((int)span.End, text.Length);
            if (start < pos || end <= start || start >= text.Length) continue;
            if (start > pos)
            {
                paragraph.Inlines.Add(new Run { Text = text[pos..start] });
            }
            paragraph.Inlines.Add(new Run
            {
                Text = text[start..end],
                Foreground = new SolidColorBrush(SyntaxTheme.Token(span.Kind, dark)),
            });
            pos = end;
        }
        if (pos < text.Length)
        {
            paragraph.Inlines.Add(new Run { Text = text[pos..] });
        }
        rtb.Blocks.Add(paragraph);
        panel.Children.Add(new ScrollViewer
        {
            Content = rtb,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Auto,
            VerticalScrollBarVisibility = ScrollBarVisibility.Disabled,
        });
        return new Border
        {
            Padding = new Thickness(12, 10, 12, 10),
            CornerRadius = new CornerRadius(6),
            BorderThickness = new Thickness(1),
            BorderBrush = new SolidColorBrush(BorderColor(dark)),
            Background = new SolidColorBrush(CodeSurface(dark)),
            Child = panel,
        };
    }

    private FrameworkElement BuildList(MdBlock.List list, bool dark)
    {
        var panel = new StackPanel { Spacing = 4, Margin = new Thickness(4, 0, 0, 0) };
        for (var i = 0; i < list.Items.Length; i++)
        {
            var item = list.Items[i];
            var marker = item.Checked switch
            {
                true => "☑",
                false => "☐",
                null => list.Ordered ? $"{list.Start + i}." : "•",
            };
            var row = new Grid { ColumnSpacing = 8 };
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            var bullet = new TextBlock
            {
                Text = marker,
                FontSize = 14,
                MinWidth = 18,
                Foreground = new SolidColorBrush(MutedColor(dark)),
                VerticalAlignment = VerticalAlignment.Top,
                Margin = new Thickness(0, 2, 0, 0),
            };
            var content = new StackPanel { Spacing = 6 };
            foreach (var child in item.Blocks)
            {
                content.Children.Add(BuildBlock(child, dark));
            }
            SetColumn(bullet, 0);
            SetColumn(content, 1);
            row.Children.Add(bullet);
            row.Children.Add(content);
            panel.Children.Add(row);
        }
        return panel;
    }

    private FrameworkElement BuildQuote(MdBlock.Quote quote, bool dark)
    {
        var inner = new StackPanel { Spacing = 6 };
        foreach (var child in quote.Blocks)
        {
            inner.Children.Add(BuildBlock(child, dark));
        }
        return new Border
        {
            BorderThickness = new Thickness(3, 0, 0, 0),
            BorderBrush = new SolidColorBrush(BorderColor(dark)),
            Padding = new Thickness(12, 4, 8, 4),
            Child = inner,
        };
    }

    private FrameworkElement BuildTable(MdBlock.Table table, bool dark)
    {
        var cols = Math.Max(table.Head.Length, table.Rows.Length > 0 ? table.Rows.Max(r => r.Length) : 0);
        if (cols == 0) return new Grid();
        var grid = new Grid();
        for (var c = 0; c < cols; c++)
        {
            grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        }
        var totalRows = (table.Head.Length > 0 ? 1 : 0) + table.Rows.Length;
        for (var r = 0; r < totalRows; r++)
        {
            grid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        }
        var borderBrush = new SolidColorBrush(BorderColor(dark));
        var headerBg = new SolidColorBrush(CodeSurface(dark));

        void AddRow(int rowIdx, MdCell[] cells, bool isHeader)
        {
            for (var c = 0; c < cols; c++)
            {
                var cell = c < cells.Length ? cells[c] : new MdCell([]);
                var rtb = BuildParagraph(
                    cell.Inlines,
                    dark,
                    fontSize: 13,
                    weight: isHeader ? FontWeights.SemiBold : null);
                var align = c < table.Aligns.Length ? table.Aligns[c] : MdAlign.None;
                rtb.HorizontalAlignment = align switch
                {
                    MdAlign.Center => HorizontalAlignment.Center,
                    MdAlign.Right => HorizontalAlignment.Right,
                    _ => HorizontalAlignment.Left,
                };
                var box = new Border
                {
                    Padding = new Thickness(10, 6, 10, 6),
                    BorderThickness = new Thickness(c == 0 ? 1 : 0, rowIdx == 0 ? 1 : 0, 1, 1),
                    BorderBrush = borderBrush,
                    Background = isHeader ? headerBg : null,
                    Child = rtb,
                };
                SetRow(box, rowIdx);
                SetColumn(box, c);
                grid.Children.Add(box);
            }
        }

        var rowIndex = 0;
        if (table.Head.Length > 0) AddRow(rowIndex++, table.Head, isHeader: true);
        foreach (var row in table.Rows) AddRow(rowIndex++, row, isHeader: false);

        return new ScrollViewer
        {
            Content = grid,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Auto,
            VerticalScrollBarVisibility = ScrollBarVisibility.Disabled,
        };
    }

    private FrameworkElement BuildRawHtml(string raw, bool dark) => new Border
    {
        Padding = new Thickness(10, 6, 10, 6),
        CornerRadius = new CornerRadius(4),
        Background = new SolidColorBrush(CodeSurface(dark)),
        Child = new TextBlock
        {
            Text = raw.TrimEnd(),
            FontFamily = new FontFamily(EditorSettings.FontFamily),
            FontSize = 12,
            TextWrapping = TextWrapping.Wrap,
            Foreground = new SolidColorBrush(MutedColor(dark)),
        },
    };

    private FrameworkElement BuildImage(string src, string alt, bool dark)
    {
        // 出于隐私保护，默认不加载远程图片，仅渲染本地相对/绝对路径图片。
        if (!src.StartsWith("http://", StringComparison.OrdinalIgnoreCase)
            && !src.StartsWith("https://", StringComparison.OrdinalIgnoreCase)
            && ResolveLocalPath(src) is { } fullPath
            && File.Exists(fullPath))
        {
            return new Image
            {
                Source = new BitmapImage(new Uri(fullPath)),
                MaxHeight = 480,
                Stretch = Stretch.Uniform,
                HorizontalAlignment = HorizontalAlignment.Left,
            };
        }
        return new Border
        {
            Padding = new Thickness(10, 6, 10, 6),
            CornerRadius = new CornerRadius(4),
            Background = new SolidColorBrush(CodeSurface(dark)),
            Child = new TextBlock
            {
                Text = string.IsNullOrEmpty(alt) ? $"[Image: {src}]" : $"[Image: {alt}] ({src})",
                FontSize = 12,
                Foreground = new SolidColorBrush(MutedColor(dark)),
            },
        };
    }

    private void HandleLink(string url)
    {
        if (string.IsNullOrWhiteSpace(url)) return;
        if (url.StartsWith('#'))
        {
            var anchor = url[1..];
            if (_headingAnchors.TryGetValue(anchor, out var target)) ScrollToElement(target);
            return;
        }
        if (url.StartsWith("http://", StringComparison.OrdinalIgnoreCase)
            || url.StartsWith("https://", StringComparison.OrdinalIgnoreCase)
            || url.StartsWith("mailto:", StringComparison.OrdinalIgnoreCase))
        {
            if (Uri.TryCreate(url, UriKind.Absolute, out var uri))
            {
                _ = Launcher.LaunchUriAsync(uri);
            }
            return;
        }
        var clean = url.Split('#')[0];
        if (ResolveLocalPath(clean) is { } local && File.Exists(local))
        {
            OpenFile?.Invoke(local);
        }
    }

    private string? ResolveLocalPath(string relativeOrAbsolute)
    {
        try
        {
            if (Path.IsPathRooted(relativeOrAbsolute)) return Path.GetFullPath(relativeOrAbsolute);
            if (_baseDir is null) return null;
            return Path.GetFullPath(Path.Combine(_baseDir, relativeOrAbsolute));
        }
        catch
        {
            return null;
        }
    }

    private static uint? SourceLineOf(MdBlock block) => block switch
    {
        MdBlock.Heading h => h.SourceLine,
        MdBlock.Paragraph p => p.SourceLine,
        MdBlock.CodeBlock c => c.SourceLine,
        MdBlock.List l => l.SourceLine,
        MdBlock.Quote q => q.SourceLine,
        MdBlock.Table t => t.SourceLine,
        MdBlock.Rule r => r.SourceLine,
        MdBlock.Html h => h.SourceLine,
        MdBlock.Image i => i.SourceLine,
        _ => null,
    };

    private static Color BorderColor(bool dark) => SyntaxTheme.Rgb(dark ? 0x393B40u : 0xDCDFE4u);

    private static Color CodeSurface(bool dark) => SyntaxTheme.Rgb(dark ? 0x2B2D30u : 0xF5F7FAu);

    private static Color MutedColor(bool dark) => SyntaxTheme.Rgb(dark ? 0x8C919Cu : 0x6C707Eu);
}
