//! Markdown 原生渲染 IR：使用 `pulldown-cmark` 将 Markdown 解析为结构化块/行内树，
//! 供 macOS（AppKit）与 Windows（WinUI 3）两端原生渲染，不引入 WebView。
//!
//! 代码块直接复用 [`crate::highlight`] 计算语法着色区间；每个顶层块附带 `source_line`
//! 用于编辑器与预览的分屏滚动同步。

use std::collections::HashMap;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::highlight::{
    HighlightSpan, SpanEncoding, highlight_with_encoding, normalize_language_name,
};

/// 超过该大小的 Markdown 文档只解析前缀并标记 `truncated = true`。
pub const MAX_MARKDOWN_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_BLOCKS: u32 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MdOptions {
    /// 是否对围栏代码块执行 tree-sitter 语法高亮。
    pub highlight_code: bool,
    /// 代码块高亮区间的偏移编码（Windows 传 `Utf8Bytes`，macOS 传 `Utf16`）。
    pub span_encoding: SpanEncoding,
    /// 最多返回的顶层块数；0 表示使用默认值（2000）。
    pub max_blocks: u32,
}

impl Default for MdOptions {
    fn default() -> Self {
        Self {
            highlight_code: true,
            span_encoding: SpanEncoding::Utf16,
            max_blocks: DEFAULT_MAX_BLOCKS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MdDocument {
    pub blocks: Vec<MdBlock>,
    /// 输入过大或块数超过上限时为 `true`，UI 可提示用户。
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MdAlign {
    None,
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MdCell {
    pub inlines: Vec<MdInline>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MdListItem {
    /// 任务列表项的勾选状态；普通列表项为 `None`。
    pub checked: Option<bool>,
    pub blocks: Vec<MdBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MdBlock {
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
        anchor: String,
        source_line: u32,
    },
    Paragraph {
        inlines: Vec<MdInline>,
        source_line: u32,
    },
    CodeBlock {
        language: Option<String>,
        text: String,
        spans: Vec<HighlightSpan>,
        source_line: u32,
    },
    List {
        ordered: bool,
        start: u32,
        items: Vec<MdListItem>,
        source_line: u32,
    },
    Quote {
        blocks: Vec<MdBlock>,
        source_line: u32,
    },
    Table {
        aligns: Vec<MdAlign>,
        head: Vec<MdCell>,
        rows: Vec<Vec<MdCell>>,
        source_line: u32,
    },
    Rule {
        source_line: u32,
    },
    Html {
        raw: String,
        source_line: u32,
    },
    Image {
        src: String,
        alt: String,
        title: String,
        source_line: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MdInline {
    Text {
        value: String,
    },
    Code {
        value: String,
    },
    Emph {
        children: Vec<MdInline>,
    },
    Strong {
        children: Vec<MdInline>,
    },
    Strike {
        children: Vec<MdInline>,
    },
    Link {
        url: String,
        title: String,
        children: Vec<MdInline>,
    },
    Image {
        src: String,
        alt: String,
        title: String,
    },
    LineBreak {
        hard: bool,
    },
}

#[uniffi::export]
pub fn render_markdown(text: String, options: MdOptions) -> MdDocument {
    let mut truncated = false;
    let slice = if text.len() > MAX_MARKDOWN_BYTES {
        truncated = true;
        let mut cut = MAX_MARKDOWN_BYTES;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        // 尽量在换行处截断，避免把最后一行拆碎。
        if let Some(nl) = text[..cut].rfind('\n') {
            &text[..nl]
        } else {
            &text[..cut]
        }
    } else {
        text.as_str()
    };

    let max_blocks = if options.max_blocks == 0 {
        DEFAULT_MAX_BLOCKS
    } else {
        options.max_blocks
    } as usize;

    let line_starts = compute_line_starts(slice);
    let mut parser_opts = Options::empty();
    parser_opts.insert(Options::ENABLE_TABLES);
    parser_opts.insert(Options::ENABLE_STRIKETHROUGH);
    parser_opts.insert(Options::ENABLE_TASKLISTS);
    parser_opts.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let mut builder = Builder::new(options, &line_starts, max_blocks);
    for (event, range) in Parser::new_ext(slice, parser_opts).into_offset_iter() {
        builder.push(event, range.start);
        if builder.truncated {
            truncated = true;
            break;
        }
    }
    let blocks = builder.finish();
    MdDocument { blocks, truncated }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn byte_to_line(line_starts: &[usize], byte: usize) -> u32 {
    line_starts
        .partition_point(|&s| s <= byte)
        .saturating_sub(1) as u32
}

enum BlockFrame {
    Root(Vec<MdBlock>),
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
        source_line: u32,
    },
    Paragraph {
        inlines: Vec<MdInline>,
        source_line: u32,
    },
    CodeBlock {
        language: Option<String>,
        text: String,
        source_line: u32,
    },
    Quote {
        blocks: Vec<MdBlock>,
        source_line: u32,
    },
    List {
        ordered: bool,
        start: u32,
        items: Vec<MdListItem>,
        source_line: u32,
    },
    ListItem {
        checked: Option<bool>,
        blocks: Vec<MdBlock>,
        pending_inlines: Vec<MdInline>,
        source_line: u32,
    },
    Table {
        aligns: Vec<MdAlign>,
        head: Vec<MdCell>,
        rows: Vec<Vec<MdCell>>,
        in_head: bool,
        current_row: Vec<MdCell>,
        current_cell: Vec<MdInline>,
        in_cell: bool,
        source_line: u32,
    },
    Html {
        raw: String,
        source_line: u32,
    },
}

enum InlineFrame {
    Emph(Vec<MdInline>),
    Strong(Vec<MdInline>),
    Strike(Vec<MdInline>),
    Link {
        url: String,
        title: String,
        children: Vec<MdInline>,
    },
    Image {
        src: String,
        title: String,
        alt: String,
    },
}

struct Builder<'a> {
    options: MdOptions,
    line_starts: &'a [usize],
    max_blocks: usize,
    blocks: Vec<BlockFrame>,
    inlines: Vec<InlineFrame>,
    anchors: HashMap<String, u32>,
    truncated: bool,
}

impl<'a> Builder<'a> {
    fn new(options: MdOptions, line_starts: &'a [usize], max_blocks: usize) -> Self {
        Self {
            options,
            line_starts,
            max_blocks,
            blocks: vec![BlockFrame::Root(Vec::new())],
            inlines: Vec::new(),
            anchors: HashMap::new(),
            truncated: false,
        }
    }

    fn finish(mut self) -> Vec<MdBlock> {
        while self.blocks.len() > 1 {
            self.pop_block();
        }
        match self.blocks.pop() {
            Some(BlockFrame::Root(v)) => v,
            _ => Vec::new(),
        }
    }

    fn push(&mut self, event: Event<'_>, byte_offset: usize) {
        let line = byte_to_line(self.line_starts, byte_offset);
        match event {
            Event::Start(tag) => self.start_tag(tag, line),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => self.push_inline(MdInline::Code {
                value: code.into_string(),
            }),
            Event::SoftBreak => self.push_inline(MdInline::LineBreak { hard: false }),
            Event::HardBreak => self.push_inline(MdInline::LineBreak { hard: true }),
            Event::Rule => self.emit_block(MdBlock::Rule { source_line: line }),
            Event::Html(html) | Event::InlineHtml(html) => match self.blocks.last_mut() {
                Some(BlockFrame::Html { raw, .. }) => raw.push_str(&html),
                _ => self.push_inline(MdInline::Text {
                    value: html.into_string(),
                }),
            },
            Event::TaskListMarker(checked) => {
                if let Some(BlockFrame::ListItem { checked: slot, .. }) = self.blocks.last_mut() {
                    *slot = Some(checked);
                }
            }
            _ => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>, line: u32) {
        match tag {
            Tag::Heading { level, .. } => {
                self.blocks.push(BlockFrame::Heading {
                    level: heading_level(level),
                    inlines: Vec::new(),
                    source_line: line,
                });
            }
            Tag::Paragraph => {
                self.blocks.push(BlockFrame::Paragraph {
                    inlines: Vec::new(),
                    source_line: line,
                });
            }
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let lang = info.trim();
                        (!lang.is_empty()).then(|| lang.to_owned())
                    }
                    CodeBlockKind::Indented => None,
                };
                self.blocks.push(BlockFrame::CodeBlock {
                    language,
                    text: String::new(),
                    source_line: line,
                });
            }
            Tag::BlockQuote(_) => {
                self.blocks.push(BlockFrame::Quote {
                    blocks: Vec::new(),
                    source_line: line,
                });
            }
            Tag::List(start) => {
                self.blocks.push(BlockFrame::List {
                    ordered: start.is_some(),
                    start: start.unwrap_or(1) as u32,
                    items: Vec::new(),
                    source_line: line,
                });
            }
            Tag::Item => {
                self.blocks.push(BlockFrame::ListItem {
                    checked: None,
                    blocks: Vec::new(),
                    pending_inlines: Vec::new(),
                    source_line: line,
                });
            }
            Tag::Table(aligns) => {
                let aligns = aligns
                    .into_iter()
                    .map(|a| match a {
                        Alignment::None => MdAlign::None,
                        Alignment::Left => MdAlign::Left,
                        Alignment::Center => MdAlign::Center,
                        Alignment::Right => MdAlign::Right,
                    })
                    .collect();
                self.blocks.push(BlockFrame::Table {
                    aligns,
                    head: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                    in_cell: false,
                    source_line: line,
                });
            }
            Tag::TableHead => {
                if let Some(BlockFrame::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.blocks.last_mut()
                {
                    *in_head = true;
                    current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(BlockFrame::Table { current_row, .. }) = self.blocks.last_mut() {
                    current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(BlockFrame::Table {
                    current_cell,
                    in_cell,
                    ..
                }) = self.blocks.last_mut()
                {
                    current_cell.clear();
                    *in_cell = true;
                }
            }
            Tag::HtmlBlock => {
                self.blocks.push(BlockFrame::Html {
                    raw: String::new(),
                    source_line: line,
                });
            }
            Tag::Emphasis => self.inlines.push(InlineFrame::Emph(Vec::new())),
            Tag::Strong => self.inlines.push(InlineFrame::Strong(Vec::new())),
            Tag::Strikethrough => self.inlines.push(InlineFrame::Strike(Vec::new())),
            Tag::Link {
                dest_url, title, ..
            } => self.inlines.push(InlineFrame::Link {
                url: dest_url.into_string(),
                title: title.into_string(),
                children: Vec::new(),
            }),
            Tag::Image {
                dest_url, title, ..
            } => self.inlines.push(InlineFrame::Image {
                src: dest_url.into_string(),
                title: title.into_string(),
                alt: String::new(),
            }),
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_)
            | TagEnd::Paragraph
            | TagEnd::CodeBlock
            | TagEnd::BlockQuote(_)
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::Table
            | TagEnd::HtmlBlock => self.pop_block(),
            TagEnd::TableHead => {
                if let Some(BlockFrame::Table {
                    in_head,
                    head,
                    current_row,
                    ..
                }) = self.blocks.last_mut()
                {
                    *in_head = false;
                    *head = std::mem::take(current_row);
                }
            }
            TagEnd::TableRow => {
                if let Some(BlockFrame::Table {
                    in_head,
                    head,
                    rows,
                    current_row,
                    ..
                }) = self.blocks.last_mut()
                {
                    let row = std::mem::take(current_row);
                    if *in_head {
                        *head = row;
                    } else {
                        rows.push(row);
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(BlockFrame::Table {
                    current_row,
                    current_cell,
                    in_cell,
                    ..
                }) = self.blocks.last_mut()
                {
                    *in_cell = false;
                    current_row.push(MdCell {
                        inlines: std::mem::take(current_cell),
                    });
                }
            }
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Link
            | TagEnd::Image => {
                if let Some(frame) = self.inlines.pop() {
                    let node = match frame {
                        InlineFrame::Emph(children) => MdInline::Emph { children },
                        InlineFrame::Strong(children) => MdInline::Strong { children },
                        InlineFrame::Strike(children) => MdInline::Strike { children },
                        InlineFrame::Link {
                            url,
                            title,
                            children,
                        } => MdInline::Link {
                            url,
                            title,
                            children,
                        },
                        InlineFrame::Image { src, title, alt } => {
                            MdInline::Image { src, alt, title }
                        }
                    };
                    self.push_inline(node);
                }
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if let Some(InlineFrame::Image { alt, .. }) = self.inlines.last_mut() {
            alt.push_str(text);
            return;
        }
        if let Some(BlockFrame::CodeBlock { text: buf, .. }) = self.blocks.last_mut() {
            buf.push_str(text);
            return;
        }
        self.push_inline(MdInline::Text {
            value: text.to_owned(),
        });
    }

    fn push_inline(&mut self, inline: MdInline) {
        if let Some(frame) = self.inlines.last_mut() {
            match frame {
                InlineFrame::Emph(v)
                | InlineFrame::Strong(v)
                | InlineFrame::Strike(v)
                | InlineFrame::Link { children: v, .. } => merge_inline(v, inline),
                InlineFrame::Image { alt, .. } => {
                    if let MdInline::Text { value } | MdInline::Code { value } = inline {
                        alt.push_str(&value);
                    }
                }
            }
            return;
        }
        match self.blocks.last_mut() {
            Some(BlockFrame::Heading { inlines, .. })
            | Some(BlockFrame::Paragraph { inlines, .. }) => merge_inline(inlines, inline),
            Some(BlockFrame::ListItem {
                pending_inlines, ..
            }) => merge_inline(pending_inlines, inline),
            Some(BlockFrame::Table {
                current_cell,
                in_cell: true,
                ..
            }) => merge_inline(current_cell, inline),
            _ => {}
        }
    }

    fn pop_block(&mut self) {
        let Some(frame) = self.blocks.pop() else {
            return;
        };
        match frame {
            BlockFrame::Root(v) => self.blocks.push(BlockFrame::Root(v)),
            BlockFrame::Heading {
                level,
                inlines,
                source_line,
            } => {
                let anchor = self.make_anchor(&plain_text(&inlines));
                self.emit_block(MdBlock::Heading {
                    level,
                    inlines,
                    anchor,
                    source_line,
                });
            }
            BlockFrame::Paragraph {
                inlines,
                source_line,
            } => {
                // 独占一整段的单张图片提升为块级 Image，便于原生控件独立居中/缩放渲染。
                if inlines.len() == 1
                    && let MdInline::Image { src, alt, title } = &inlines[0]
                {
                    self.emit_block(MdBlock::Image {
                        src: src.clone(),
                        alt: alt.clone(),
                        title: title.clone(),
                        source_line,
                    });
                } else {
                    self.emit_block(MdBlock::Paragraph {
                        inlines,
                        source_line,
                    });
                }
            }
            BlockFrame::CodeBlock {
                language,
                text,
                source_line,
            } => {
                let spans = if self.options.highlight_code
                    && let Some(lang) = language.as_deref().and_then(normalize_language_name)
                {
                    highlight_with_encoding(
                        lang.to_owned(),
                        text.clone(),
                        self.options.span_encoding,
                    )
                } else {
                    Vec::new()
                };
                self.emit_block(MdBlock::CodeBlock {
                    language,
                    text,
                    spans,
                    source_line,
                });
            }
            BlockFrame::Quote {
                blocks,
                source_line,
            } => self.emit_block(MdBlock::Quote {
                blocks,
                source_line,
            }),
            BlockFrame::List {
                ordered,
                start,
                items,
                source_line,
            } => self.emit_block(MdBlock::List {
                ordered,
                start,
                items,
                source_line,
            }),
            BlockFrame::ListItem {
                checked,
                mut blocks,
                pending_inlines,
                source_line,
            } => {
                if !pending_inlines.is_empty() {
                    blocks.insert(
                        0,
                        MdBlock::Paragraph {
                            inlines: pending_inlines,
                            source_line,
                        },
                    );
                }
                if let Some(BlockFrame::List { items, .. }) = self.blocks.last_mut() {
                    items.push(MdListItem { checked, blocks });
                }
            }
            BlockFrame::Table {
                aligns,
                head,
                rows,
                source_line,
                ..
            } => self.emit_block(MdBlock::Table {
                aligns,
                head,
                rows,
                source_line,
            }),
            BlockFrame::Html { raw, source_line } => {
                self.emit_block(MdBlock::Html { raw, source_line });
            }
        }
    }

    fn emit_block(&mut self, block: MdBlock) {
        match self.blocks.last_mut() {
            Some(BlockFrame::Root(v)) => {
                if v.len() >= self.max_blocks {
                    self.truncated = true;
                    return;
                }
                v.push(block);
            }
            Some(BlockFrame::Quote { blocks, .. }) => blocks.push(block),
            Some(BlockFrame::ListItem {
                blocks,
                pending_inlines,
                source_line,
                ..
            }) => {
                if !pending_inlines.is_empty() {
                    let inlines = std::mem::take(pending_inlines);
                    blocks.push(MdBlock::Paragraph {
                        inlines,
                        source_line: *source_line,
                    });
                }
                blocks.push(block);
            }
            _ => {}
        }
    }

    fn make_anchor(&mut self, heading: &str) -> String {
        let mut slug = String::new();
        let mut prev_dash = false;
        for c in heading.trim().chars() {
            if c.is_alphanumeric() || c == '_' {
                for lc in c.to_lowercase() {
                    slug.push(lc);
                }
                prev_dash = false;
            } else if (c.is_whitespace() || c == '-') && !slug.is_empty() && !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        while slug.ends_with('-') {
            slug.pop();
        }
        let base = if slug.is_empty() {
            "section".to_owned()
        } else {
            slug
        };
        let count = self.anchors.entry(base.clone()).or_insert(0);
        let anchor = if *count == 0 {
            base
        } else {
            format!("{base}-{}", *count)
        };
        *count += 1;
        anchor
    }
}

fn merge_inline(target: &mut Vec<MdInline>, inline: MdInline) {
    if let MdInline::Text { value } = &inline
        && let Some(MdInline::Text { value: prev }) = target.last_mut()
    {
        prev.push_str(value);
        return;
    }
    target.push(inline);
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn plain_text(inlines: &[MdInline]) -> String {
    let mut out = String::new();
    for node in inlines {
        match node {
            MdInline::Text { value } | MdInline::Code { value } => out.push_str(value),
            MdInline::Emph { children }
            | MdInline::Strong { children }
            | MdInline::Strike { children }
            | MdInline::Link { children, .. } => out.push_str(&plain_text(children)),
            MdInline::Image { alt, .. } => out.push_str(alt),
            MdInline::LineBreak { .. } => out.push(' '),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::TokenKind;

    #[test]
    fn parses_headings_anchors_and_source_lines() {
        let md = "# Hello World\n\nParagraph text.\n\n## Hello World\n";
        let doc = render_markdown(md.into(), MdOptions::default());
        assert!(!doc.truncated);
        assert_eq!(doc.blocks.len(), 3);
        match &doc.blocks[0] {
            MdBlock::Heading {
                level,
                anchor,
                source_line,
                ..
            } => {
                assert_eq!(*level, 1);
                assert_eq!(anchor, "hello-world");
                assert_eq!(*source_line, 0);
            }
            other => panic!("expected heading, got {other:?}"),
        }
        match &doc.blocks[2] {
            MdBlock::Heading {
                level,
                anchor,
                source_line,
                ..
            } => {
                assert_eq!(*level, 2);
                assert_eq!(anchor, "hello-world-1");
                assert_eq!(*source_line, 4);
            }
            other => panic!("expected second heading, got {other:?}"),
        }
    }

    #[test]
    fn highlights_fenced_code_blocks_and_parses_tables_and_tasks() {
        let md = "\
- [x] Done task
- [ ] Pending task

| Name | Value |
|:-----|------:|
| a    | 1     |

```rust
fn main() { let x = 1; }
```
";
        let doc = render_markdown(
            md.into(),
            MdOptions {
                highlight_code: true,
                span_encoding: SpanEncoding::Utf8Bytes,
                max_blocks: 0,
            },
        );
        assert_eq!(doc.blocks.len(), 3);

        match &doc.blocks[0] {
            MdBlock::List { ordered, items, .. } => {
                assert!(!ordered);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].checked, Some(true));
                assert_eq!(items[1].checked, Some(false));
            }
            other => panic!("expected list, got {other:?}"),
        }

        match &doc.blocks[1] {
            MdBlock::Table {
                aligns, head, rows, ..
            } => {
                assert_eq!(aligns, &[MdAlign::Left, MdAlign::Right]);
                assert_eq!(head.len(), 2);
                assert_eq!(rows.len(), 1);
            }
            other => panic!("expected table, got {other:?}"),
        }

        match &doc.blocks[2] {
            MdBlock::CodeBlock {
                language, spans, ..
            } => {
                assert_eq!(language.as_deref(), Some("rust"));
                assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
                assert!(spans.iter().any(|s| s.kind == TokenKind::Number));
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }

    #[test]
    fn truncates_oversized_or_many_block_documents() {
        let md = "p1\n\np2\n\np3\n\np4\n";
        let doc = render_markdown(
            md.into(),
            MdOptions {
                highlight_code: false,
                span_encoding: SpanEncoding::Utf16,
                max_blocks: 2,
            },
        );
        assert!(doc.truncated);
        assert_eq!(doc.blocks.len(), 2);
    }
}
