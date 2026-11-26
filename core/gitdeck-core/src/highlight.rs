//! 语法高亮：用 tree-sitter 解析源码，输出按 UTF-16 偏移表示的着色区间。
//!
//! macOS（NSString）与 Windows（.NET string）都以 UTF-16 编址文本，
//! 因此偏移在核心里统一换算，两端可直接用于设置文本属性。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use tree_sitter::{
    InputEdit, Language, Parser, Point, Query, QueryCursor, StreamingIterator, Tree,
};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

use crate::diff::TextRange;

/// 高亮偏移编码：macOS（NSString）使用 UTF-16，Windows（Scintilla）直接使用 UTF-8 字节偏移。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Enum)]
pub enum SpanEncoding {
    #[default]
    Utf16,
    Utf8Bytes,
}

/// 高亮类别，由 UI 映射到配色方案中的颜色（对应 IDEA 的 Color Scheme 条目）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum TokenKind {
    Keyword,
    String,
    /// 正则、符号、链接等特殊字符串。
    StringSpecial,
    Escape,
    Comment,
    Number,
    Constant,
    Function,
    Type,
    Parameter,
    Property,
    Operator,
    Punctuation,
    Tag,
    Attribute,
    Namespace,
    Label,
    Heading,
    Emphasis,
    Strong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct HighlightSpan {
    /// UTF-16 偏移（含）。
    pub start: u32,
    /// UTF-16 偏移（不含）。
    pub end: u32,
    pub kind: TokenKind,
}

/// 超过该大小的文件不做高亮（IDEA 对大文件同样会关闭代码分析）。
pub const MAX_HIGHLIGHT_BYTES: usize = 2 * 1024 * 1024;

/// tree-sitter 捕获名 → 类别。未列出的捕获（例如普通 `variable`）不着色，与 IDEA 默认配色一致。
/// 匹配时取最长前缀，例如 `function.method.call` 会匹配 `function.method`。
const CAPTURES: &[(&str, TokenKind)] = &[
    ("attribute", TokenKind::Attribute),
    ("boolean", TokenKind::Constant),
    ("character", TokenKind::String),
    ("comment", TokenKind::Comment),
    ("constant", TokenKind::Constant),
    // 数字字面量与 true / null 等共用该捕获，按内容细分，见 `refine_builtin`。
    ("constant.builtin", TokenKind::Constant),
    ("constructor", TokenKind::Type),
    ("escape", TokenKind::Escape),
    ("float", TokenKind::Number),
    ("function", TokenKind::Function),
    ("function.builtin", TokenKind::Function),
    ("function.macro", TokenKind::Function),
    ("function.method", TokenKind::Function),
    ("keyword", TokenKind::Keyword),
    ("label", TokenKind::Label),
    ("markup.bold", TokenKind::Strong),
    ("markup.emphasis", TokenKind::Emphasis),
    ("markup.heading", TokenKind::Heading),
    ("markup.italic", TokenKind::Emphasis),
    ("markup.link", TokenKind::StringSpecial),
    ("markup.list", TokenKind::Keyword),
    ("markup.quote", TokenKind::Comment),
    ("markup.raw", TokenKind::String),
    ("markup.strikethrough", TokenKind::Comment),
    ("markup.strong", TokenKind::Strong),
    ("module", TokenKind::Namespace),
    ("namespace", TokenKind::Namespace),
    ("number", TokenKind::Number),
    ("operator", TokenKind::Operator),
    ("property", TokenKind::Property),
    ("punctuation", TokenKind::Punctuation),
    ("string", TokenKind::String),
    ("string.escape", TokenKind::Escape),
    ("string.special", TokenKind::StringSpecial),
    ("tag", TokenKind::Tag),
    ("text.emphasis", TokenKind::Emphasis),
    ("text.literal", TokenKind::String),
    ("text.reference", TokenKind::StringSpecial),
    ("text.strong", TokenKind::Strong),
    ("text.title", TokenKind::Heading),
    ("text.uri", TokenKind::StringSpecial),
    ("type", TokenKind::Type),
    ("type.builtin", TokenKind::Type),
    // self / this 等按关键字着色。
    ("variable.builtin", TokenKind::Keyword),
    ("variable.parameter", TokenKind::Parameter),
];

/// 按文件路径推断语言标识；不支持的文件返回 `None`。
#[uniffi::export]
pub fn language_for_path(path: String) -> Option<String> {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&path)
        .to_ascii_lowercase();
    let by_name = match name.as_str() {
        "cargo.lock" | "pipfile" => Some("toml"),
        ".bashrc" | ".zshrc" | ".bash_profile" | ".profile" => Some("bash"),
        _ => None,
    };
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let language = by_name.or(match ext {
        "rs" => Some("rust"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "jsx" => Some("jsx"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("tsx"),
        "py" | "pyi" => Some("python"),
        "go" => Some("go"),
        "java" => Some("java"),
        "c" | "h" => Some("c"),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some("cpp"),
        "cs" => Some("csharp"),
        "json" => Some("json"),
        "html" | "htm" => Some("html"),
        "css" => Some("css"),
        "sh" | "bash" | "zsh" => Some("bash"),
        "md" | "markdown" => Some("markdown"),
        "yml" | "yaml" => Some("yaml"),
        "toml" => Some("toml"),
        "swift" => Some("swift"),
        _ => None,
    });
    language.map(str::to_owned)
}

/// 对整段文本做高亮（UTF-16 偏移）。语言不支持、文本过大或解析失败时返回空列表。
#[uniffi::export]
pub fn highlight(language: String, text: String) -> Vec<HighlightSpan> {
    highlight_with_encoding(language, text, SpanEncoding::Utf16)
}

/// 对整段文本做高亮，按指定编码返回偏移（Windows Scintilla 可直接请求 `Utf8Bytes`，省去二次换算）。
#[uniffi::export]
pub fn highlight_with_encoding(
    language: String,
    text: String,
    encoding: SpanEncoding,
) -> Vec<HighlightSpan> {
    if text.len() > MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }
    let Some(config) = configuration(&language) else {
        return Vec::new();
    };
    let mut highlighter = Highlighter::new();
    let Ok(events) = highlighter.highlight(config, text.as_bytes(), None, None, |name| {
        injection_configuration(name)
    }) else {
        return Vec::new();
    };

    let mut spans: Vec<HighlightSpan> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut offsets = (encoding == SpanEncoding::Utf16).then(|| Utf16Offsets::new(&text));
    for event in events {
        match event {
            Ok(HighlightEvent::HighlightStart(h)) => stack.push(h.0),
            Ok(HighlightEvent::HighlightEnd) => {
                stack.pop();
            }
            Ok(HighlightEvent::Source { start, end }) => {
                let Some(&capture) = stack.last() else {
                    continue;
                };
                let (name, kind) = CAPTURES[capture];
                let kind = if name == "constant.builtin" {
                    refine_builtin(&text[start..end])
                } else {
                    kind
                };
                let (start, end) = match offsets.as_mut() {
                    Some(off) => (off.at(start), off.at(end)),
                    None => {
                        let bytes = text.as_bytes();
                        let s = if start > 0
                            && bytes[start - 1] == b'\r'
                            && bytes.get(start) == Some(&b'\n')
                        {
                            start - 1
                        } else {
                            start
                        };
                        let e =
                            if end > s && bytes[end - 1] == b'\r' && bytes.get(end) == Some(&b'\n')
                            {
                                end - 1
                            } else {
                                end
                            };
                        (s as u32, e as u32)
                    }
                };
                if end <= start {
                    continue;
                }
                // 合并相邻的同类区间，减少 UI 需要设置的属性段。
                match spans.last_mut() {
                    Some(last) if last.kind == kind && last.end == start => last.end = end,
                    _ => spans.push(HighlightSpan { start, end, kind }),
                }
            }
            Err(_) => break,
        }
    }
    spans
}

struct CompiledQuery {
    language: Language,
    query: Query,
    /// query 的 capture index → `CAPTURES` 下标（未识别的捕获为 `None`）。
    capture_map: Vec<Option<usize>>,
}

static QUERIES: LazyLock<Mutex<HashMap<String, Option<Arc<CompiledQuery>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn compiled_query(language: &str) -> Option<Arc<CompiledQuery>> {
    let mut cache = QUERIES.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry(language.to_owned())
        .or_insert_with(|| build_compiled_query(language).map(Arc::new))
        .clone()
}

fn build_compiled_query(language: &str) -> Option<CompiledQuery> {
    let (lang, highlights) = language_spec(language)?;
    let query = Query::new(&lang, &highlights).ok()?;
    let capture_map = query
        .capture_names()
        .iter()
        .map(|name| match_capture_index(name))
        .collect();
    Some(CompiledQuery {
        language: lang,
        query,
        capture_map,
    })
}

/// 按最长前缀匹配 `CAPTURES`，与 `tree-sitter-highlight` 的规则一致。
fn match_capture_index(capture_name: &str) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (idx, (prefix, _)) in CAPTURES.iter().enumerate() {
        let matches = capture_name == *prefix
            || capture_name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'));
        if matches && best.is_none_or(|(_, len)| prefix.len() > len) {
            best = Some((idx, prefix.len()));
        }
    }
    best.map(|(idx, _)| idx)
}

struct HighlightSessionInner {
    encoding: SpanEncoding,
    compiled: Option<Arc<CompiledQuery>>,
    parser: Parser,
    tree: Option<Tree>,
    text: String,
}

impl HighlightSessionInner {
    fn reparse(&mut self, old_tree: Option<&Tree>) {
        if self.text.len() > MAX_HIGHLIGHT_BYTES || self.compiled.is_none() {
            self.tree = None;
            return;
        }
        self.tree = self.parser.parse(&self.text, old_tree);
    }

    fn query_range(&self, start_byte: usize, end_byte: usize) -> Vec<HighlightSpan> {
        let (Some(compiled), Some(tree)) = (&self.compiled, &self.tree) else {
            return Vec::new();
        };
        let end_byte = end_byte.min(self.text.len());
        let start_byte = start_byte.min(end_byte);
        if start_byte >= end_byte {
            return Vec::new();
        }

        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(start_byte..end_byte);
        let mut raw: Vec<(usize, usize, TokenKind)> = Vec::new();
        let mut captures = cursor.captures(&compiled.query, tree.root_node(), self.text.as_bytes());
        while let Some((m, capture_idx)) = captures.next() {
            let cap = m.captures()[*capture_idx];
            let Some(mapped_idx) = compiled.capture_map[cap.index as usize] else {
                continue;
            };
            let range = cap.node.byte_range();
            let s = range.start.max(start_byte);
            let e = range.end.min(end_byte);
            if s >= e {
                continue;
            }
            let (name, kind) = CAPTURES[mapped_idx];
            let kind = if name == "constant.builtin" {
                refine_builtin(&self.text[range.start..range.end])
            } else {
                kind
            };
            raw.push((s, e, kind));
        }

        // 展平重叠区间：按起点升序，保留外层不冲突部分，避免重叠导致样式错乱。
        let mut spans: Vec<HighlightSpan> = Vec::with_capacity(raw.len());
        let mut offsets =
            (self.encoding == SpanEncoding::Utf16).then(|| Utf16Offsets::new(&self.text));
        let mut last_end = 0usize;
        for (s, e, kind) in raw {
            let s = s.max(last_end);
            if s >= e {
                continue;
            }
            last_end = e;
            let (start, end) = match offsets.as_mut() {
                Some(off) => (off.at(s), off.at(e)),
                None => (s as u32, e as u32),
            };
            match spans.last_mut() {
                Some(last) if last.kind == kind && last.end == start => last.end = end,
                _ => spans.push(HighlightSpan { start, end, kind }),
            }
        }
        spans
    }
}

/// 增量语法高亮会话：持有 `tree-sitter` 语法树，支持单次编辑后的增量重解析与视口范围查询。
#[derive(uniffi::Object)]
pub struct HighlightSession {
    inner: Mutex<HighlightSessionInner>,
}

#[uniffi::export]
impl HighlightSession {
    #[uniffi::constructor]
    pub fn new(language: String, text: String, encoding: SpanEncoding) -> Arc<Self> {
        let compiled = compiled_query(&language);
        let mut parser = Parser::new();
        if let Some(c) = &compiled {
            let _ = parser.set_language(&c.language);
        }
        let mut inner = HighlightSessionInner {
            encoding,
            compiled,
            parser,
            tree: None,
            text,
        };
        inner.reparse(None);
        Arc::new(Self {
            inner: Mutex::new(inner),
        })
    }

    /// 整篇替换文本（例如从磁盘重新加载文件）。
    pub fn set_text(&self, text: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.text = text;
        inner.reparse(None);
    }

    /// 应用一次增量编辑（UTF-8 字节区间 `[start_byte, old_end_byte)` 替换为 `new_text`），
    /// 返回需要重新着色的 UTF-8 字节范围。
    pub fn apply_edit(&self, start_byte: u32, old_end_byte: u32, new_text: String) -> TextRange {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = inner.text.len();
        let start = (start_byte as usize).min(len);
        let old_end = (old_end_byte as usize).clamp(start, len);
        // 保证落在 UTF-8 字符边界上，避免非法切片 panic。
        if !inner.text.is_char_boundary(start) || !inner.text.is_char_boundary(old_end) {
            return TextRange {
                start: 0,
                end: inner.text.len() as u32,
            };
        }
        let new_end = start + new_text.len();
        let start_position = point_at_byte(&inner.text, start);
        let old_end_position = point_at_byte(&inner.text, old_end);

        inner.text.replace_range(start..old_end, &new_text);
        let new_end_position = point_at_byte(&inner.text, new_end);

        let mut dirty_start = start;
        let mut dirty_end = new_end;
        if let Some(mut old_tree) = inner.tree.take() {
            old_tree.edit(&InputEdit {
                start_byte: start,
                old_end_byte: old_end,
                new_end_byte: new_end,
                start_position,
                old_end_position,
                new_end_position,
            });
            inner.reparse(Some(&old_tree));
            if let Some(new_tree) = &inner.tree {
                for r in old_tree.changed_ranges(new_tree) {
                    dirty_start = dirty_start.min(r.start_byte);
                    dirty_end = dirty_end.max(r.end_byte);
                }
            }
        } else {
            inner.reparse(None);
            dirty_start = 0;
            dirty_end = inner.text.len();
        }
        TextRange {
            start: dirty_start as u32,
            end: dirty_end.min(inner.text.len()) as u32,
        }
    }

    /// 仅查询指定 UTF-8 字节范围 `[start_byte, end_byte)` 内的高亮区间（适合视口或脏区着色）。
    pub fn highlight_range(&self, start_byte: u32, end_byte: u32) -> Vec<HighlightSpan> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.query_range(start_byte as usize, end_byte as usize)
    }

    /// 查询整篇文档的高亮区间（直接复用已解析的语法树）。
    pub fn highlight_all(&self) -> Vec<HighlightSpan> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.query_range(0, inner.text.len())
    }
}

fn point_at_byte(text: &str, byte_offset: usize) -> Point {
    let prefix = &text.as_bytes()[..byte_offset.min(text.len())];
    let mut row = 0usize;
    let mut last_nl = 0usize;
    for (i, &b) in prefix.iter().enumerate() {
        if b == b'\n' {
            row += 1;
            last_nl = i + 1;
        }
    }
    Point {
        row,
        column: prefix.len() - last_nl,
    }
}

/// `constant.builtin` 细分：数字字面量按数字着色，`true` / `null` / `None` 等按关键字着色（与 IDEA 一致）。
fn refine_builtin(token: &str) -> TokenKind {
    let mut chars = token.chars();
    match (chars.next(), chars.next()) {
        (Some(c), _) if c.is_ascii_digit() => TokenKind::Number,
        (Some('-' | '.'), Some(c)) if c.is_ascii_digit() => TokenKind::Number,
        _ => TokenKind::Keyword,
    }
}

/// 把 Markdown 围栏代码块信息串或注入名规范化为内部语言标识。
pub(crate) fn normalize_language_name(name: &str) -> Option<&'static str> {
    let key = name
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match key.as_str() {
        "rust" | "rs" => Some("rust"),
        "javascript" | "js" | "mjs" | "cjs" => Some("javascript"),
        "jsx" => Some("jsx"),
        "typescript" | "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("tsx"),
        "python" | "py" | "pyi" => Some("python"),
        "go" | "golang" => Some("go"),
        "java" => Some("java"),
        "c" => Some("c"),
        "cpp" | "c++" | "cc" | "cxx" | "hpp" => Some("cpp"),
        "csharp" | "c#" | "cs" => Some("csharp"),
        "json" | "jsonc" => Some("json"),
        "html" | "htm" | "xml" => Some("html"),
        "css" => Some("css"),
        "bash" | "sh" | "shell" | "zsh" => Some("bash"),
        "markdown" | "md" => Some("markdown"),
        "markdown_inline" => Some("markdown_inline"),
        "yaml" | "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "swift" => Some("swift"),
        _ => None,
    }
}

/// 编译好的高亮配置按语言懒加载并永久缓存为 `'static`，供 tree-sitter 注入回调无锁复用。
fn configuration(language: &str) -> Option<&'static HighlightConfiguration> {
    let canonical = normalize_language_name(language)?;
    macro_rules! cached {
        ($lang:expr) => {{
            static CELL: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
            CELL.get_or_init(|| build_configuration($lang)).as_ref()
        }};
    }
    match canonical {
        "rust" => cached!("rust"),
        "javascript" => cached!("javascript"),
        "jsx" => cached!("jsx"),
        "typescript" => cached!("typescript"),
        "tsx" => cached!("tsx"),
        "python" => cached!("python"),
        "go" => cached!("go"),
        "java" => cached!("java"),
        "c" => cached!("c"),
        "cpp" => cached!("cpp"),
        "csharp" => cached!("csharp"),
        "json" => cached!("json"),
        "html" => cached!("html"),
        "css" => cached!("css"),
        "bash" => cached!("bash"),
        "markdown" => cached!("markdown"),
        "markdown_inline" => cached!("markdown_inline"),
        "yaml" => cached!("yaml"),
        "toml" => cached!("toml"),
        "swift" => cached!("swift"),
        _ => None,
    }
}

fn injection_configuration(name: &str) -> Option<&'static HighlightConfiguration> {
    configuration(name)
}

fn build_configuration(language: &str) -> Option<HighlightConfiguration> {
    let (lang, highlights, injections) = language_spec_with_injections(language)?;
    let mut config =
        HighlightConfiguration::new(lang, language, &highlights, &injections, "").ok()?;
    let names: Vec<&str> = CAPTURES.iter().map(|(name, _)| *name).collect();
    config.configure(&names);
    Some(config)
}

fn language_spec(language: &str) -> Option<(tree_sitter::Language, String)> {
    let (lang, highlights, _) = language_spec_with_injections(language)?;
    Some((lang, highlights))
}

fn language_spec_with_injections(
    language: &str,
) -> Option<(tree_sitter::Language, String, String)> {
    use tree_sitter_javascript as js;
    // 部分语法的查询是在基础语言上扩展的，需要拼接：更具体的查询放在前面优先匹配。
    let (lang, highlights, injections): (tree_sitter::Language, String, String) = match language {
        "rust" => (
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "javascript" => (
            js::LANGUAGE.into(),
            js::HIGHLIGHT_QUERY.into(),
            String::new(),
        ),
        "jsx" => (
            js::LANGUAGE.into(),
            [js::JSX_HIGHLIGHT_QUERY, js::HIGHLIGHT_QUERY].concat(),
            String::new(),
        ),
        "typescript" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            [
                tree_sitter_typescript::HIGHLIGHTS_QUERY,
                js::HIGHLIGHT_QUERY,
            ]
            .concat(),
            String::new(),
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            [
                tree_sitter_typescript::HIGHLIGHTS_QUERY,
                js::JSX_HIGHLIGHT_QUERY,
                js::HIGHLIGHT_QUERY,
            ]
            .concat(),
            String::new(),
        ),
        "python" => (
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "go" => (
            tree_sitter_go::LANGUAGE.into(),
            tree_sitter_go::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "java" => (
            tree_sitter_java::LANGUAGE.into(),
            tree_sitter_java::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "c" => (
            tree_sitter_c::LANGUAGE.into(),
            tree_sitter_c::HIGHLIGHT_QUERY.into(),
            String::new(),
        ),
        "cpp" => (
            tree_sitter_cpp::LANGUAGE.into(),
            [
                tree_sitter_cpp::HIGHLIGHT_QUERY,
                tree_sitter_c::HIGHLIGHT_QUERY,
            ]
            .concat(),
            String::new(),
        ),
        "csharp" => (
            tree_sitter_c_sharp::LANGUAGE.into(),
            tree_sitter_c_sharp::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "json" => (
            tree_sitter_json::LANGUAGE.into(),
            tree_sitter_json::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "html" => (
            tree_sitter_html::LANGUAGE.into(),
            tree_sitter_html::HIGHLIGHTS_QUERY.into(),
            tree_sitter_html::INJECTIONS_QUERY.into(),
        ),
        "css" => (
            tree_sitter_css::LANGUAGE.into(),
            tree_sitter_css::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "bash" => (
            tree_sitter_bash::LANGUAGE.into(),
            tree_sitter_bash::HIGHLIGHT_QUERY.into(),
            String::new(),
        ),
        "markdown" => (
            tree_sitter_md::LANGUAGE.into(),
            tree_sitter_md::HIGHLIGHT_QUERY_BLOCK.into(),
            tree_sitter_md::INJECTION_QUERY_BLOCK.into(),
        ),
        "markdown_inline" => (
            tree_sitter_md::INLINE_LANGUAGE.into(),
            tree_sitter_md::HIGHLIGHT_QUERY_INLINE.into(),
            tree_sitter_md::INJECTION_QUERY_INLINE.into(),
        ),
        "yaml" => (
            tree_sitter_yaml::LANGUAGE.into(),
            tree_sitter_yaml::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "toml" => (
            tree_sitter_toml_ng::LANGUAGE.into(),
            tree_sitter_toml_ng::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        "swift" => (
            tree_sitter_swift::LANGUAGE.into(),
            tree_sitter_swift::HIGHLIGHTS_QUERY.into(),
            String::new(),
        ),
        _ => return None,
    };
    Some((lang, highlights, injections))
}

/// 把单调递增的 UTF-8 字节偏移换算为 UTF-16 偏移。
struct Utf16Offsets<'a> {
    text: &'a str,
    byte: usize,
    utf16: u32,
}

impl<'a> Utf16Offsets<'a> {
    fn new(text: &'a str) -> Self {
        Utf16Offsets {
            text,
            byte: 0,
            utf16: 0,
        }
    }

    fn at(&mut self, byte: usize) -> u32 {
        if byte < self.byte {
            // 理论上事件按偏移递增；万一回退则从头计算。
            self.byte = 0;
            self.utf16 = 0;
        }
        let byte = byte.min(self.text.len());
        for c in self.text[self.byte..byte].chars() {
            self.utf16 += c.len_utf16() as u32;
        }
        self.byte = byte;
        self.utf16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 支持的语言标识。
    const LANGUAGES: &[&str] = &[
        "bash",
        "c",
        "cpp",
        "csharp",
        "css",
        "go",
        "html",
        "java",
        "javascript",
        "json",
        "jsx",
        "markdown",
        "python",
        "rust",
        "swift",
        "toml",
        "tsx",
        "typescript",
        "yaml",
    ];

    fn kinds_of(language: &str, text: &str) -> Vec<(String, TokenKind)> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        highlight(language.into(), text.into())
            .into_iter()
            .map(|s| {
                (
                    String::from_utf16_lossy(&utf16[s.start as usize..s.end as usize]),
                    s.kind,
                )
            })
            .collect()
    }

    #[test]
    fn every_language_configuration_compiles() {
        for language in LANGUAGES {
            assert!(
                configuration(language).is_some(),
                "{language} query failed to compile"
            );
        }
    }

    #[test]
    fn highlights_rust_tokens() {
        let spans = kinds_of(
            "rust",
            "// note\nfn main() { let s = \"hi\"; let n = 42; }\n",
        );
        assert!(
            spans.contains(&("// note".into(), TokenKind::Comment)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("fn".into(), TokenKind::Keyword)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("main".into(), TokenKind::Function)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("\"hi\"".into(), TokenKind::String)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("42".into(), TokenKind::Number)),
            "{spans:?}"
        );
    }

    #[test]
    fn builtin_constants_split_into_numbers_and_keywords() {
        let spans = kinds_of("python", "x = None\ny = 3.5\nz = True\n");
        assert!(
            spans.contains(&("None".into(), TokenKind::Keyword)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("True".into(), TokenKind::Keyword)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("3.5".into(), TokenKind::Number)),
            "{spans:?}"
        );
    }

    #[test]
    fn offsets_are_utf16_with_cjk_and_emoji() {
        // “中文”各占 1 个 UTF-16 单元，emoji 占 2 个；字符串起点应为 UTF-16 下标。
        let text = "// 中文😀\nlet s = \"x\";";
        let spans = kinds_of("typescript", text);
        assert!(
            spans.contains(&("// 中文😀".into(), TokenKind::Comment)),
            "{spans:?}"
        );
        assert!(
            spans.contains(&("\"x\"".into(), TokenKind::String)),
            "{spans:?}"
        );
    }

    #[test]
    fn unsupported_or_huge_input_yields_nothing() {
        assert!(highlight("cobol".into(), "IDENTIFICATION DIVISION.".into()).is_empty());
        let huge = "a".repeat(MAX_HIGHLIGHT_BYTES + 1);
        assert!(highlight("rust".into(), huge).is_empty());
    }

    #[test]
    fn detects_language_from_path() {
        let cases = [
            ("src/main.rs", Some("rust")),
            ("C:\\work\\App.TSX", Some("tsx")),
            ("include/foo.hpp", Some("cpp")),
            ("Cargo.lock", Some("toml")),
            ("docs/README.md", Some("markdown")),
            ("Makefile", None),
            ("archive.tar.gz", None),
        ];
        for (path, expected) in cases {
            assert_eq!(
                language_for_path(path.into()).as_deref(),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn utf8_byte_offsets_and_incremental_session_work() {
        let text = "// 中文\nfn main() { let x = 42; }\n";
        let utf8_spans =
            highlight_with_encoding("rust".into(), text.into(), SpanEncoding::Utf8Bytes);
        let comment = utf8_spans
            .iter()
            .find(|s| s.kind == TokenKind::Comment)
            .expect("comment span");
        assert_eq!(
            &text[comment.start as usize..comment.end as usize],
            "// 中文"
        );

        let session = HighlightSession::new("rust".into(), text.into(), SpanEncoding::Utf8Bytes);
        let all = session.highlight_all();
        assert!(all.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(all.iter().any(|s| s.kind == TokenKind::Number));

        // 增量替换 `42` -> `"hi"`，验证重新查询后变为 String
        let pos = text.find("42").unwrap() as u32;
        let dirty = session.apply_edit(pos, pos + 2, "\"hi\"".into());
        assert!(dirty.end > dirty.start);
        let ranged = session.highlight_range(0, (text.len() + 2) as u32);
        assert!(ranged.iter().any(|s| s.kind == TokenKind::String));
    }

    #[test]
    fn highlights_markdown_inline_and_fenced_code_blocks() {
        let md = "# Title\n\nSome **bold**, *italic*, `code`, and [link](https://example.com).\n\n```rust\nfn hello() { let n = 42; }\n```\n";
        let spans = kinds_of("markdown", md);
        assert!(
            spans.iter().any(|(_, k)| *k == TokenKind::Heading),
            "expected heading: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|(t, k)| t.contains("fn") && *k == TokenKind::Keyword),
            "expected injected rust keyword: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|(t, k)| t.contains("42") && *k == TokenKind::Number),
            "expected injected rust number: {spans:?}"
        );
        assert!(
            spans.iter().any(|(_, k)| matches!(
                k,
                TokenKind::Strong
                    | TokenKind::Emphasis
                    | TokenKind::StringSpecial
                    | TokenKind::String
            )),
            "expected markdown inline tokens: {spans:?}"
        );
    }
}
