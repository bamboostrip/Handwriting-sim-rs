//! 原生 Markdown 导入：把 Markdown 转成现有段落 IR（`Paragraph` + `TextRun`），
//! 再交给 [`crate::core::layout::layout_paragraphs_styled_with_math`] 复用现有
//! 手写排版、公式渲染、角色与导出链路（对应 issue #12 的 Markdown 导入诉求）。
//!
//! 已支持：
//! - 标题（按级别放大字号）、正文段落（默认首行缩进 2 字符）、引用、分隔线；
//! - 有序 / 无序 / 任务列表（可嵌套，带前缀）；
//! - 围栏 / 缩进代码块（保留原文，字号略小）与行内代码（按普通文字排）；
//! - 表格（按字符显示宽度对齐成文本表格，公式与图片占位保留）；
//! - 行内 `$…$`、`\(…\)` 与块级 `$$…$$`、`\[…\]`（保留定界符交给现有公式扫描器）；
//! - 图片占位（`［图片：alt］`），链接只保留文字；
//! - 基础 HTML：`<br>`、`<p>`、`<noindent>`、`<img>`。
//!
//! 明确不做 / 近似：
//! - 强制分页 `<newpage>` 目前没有对应的 IR，遇到时忽略并给出一条 warning；
//! - 粗体/斜体/删除线没有字形级样式，去掉标记保留文字；
//! - 表格用等宽文本近似，不保证比例字体下像素级列对齐；列表续行没有悬挂缩进；
//! - 代码块不切换等宽字体（沿用主字体，字号 × 0.85）。

use std::path::Path;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::core::models::{Align, Paragraph, TextRun, TextRunStyle};

/// 正文首行缩进（字符数 em）。
const BODY_INDENT_EM: f32 = 2.0;
/// 代码块相对正文字号。
const CODE_FONT_SCALE: f32 = 0.85;
/// 表格相对正文字号。
const TABLE_FONT_SCALE: f32 = 0.9;

/// Markdown 导入结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MarkdownImport {
    /// 转换后的段落（含 runs / 缩进 / 对齐），可直接填进 `HandwritingParams.paragraphs`。
    pub paragraphs: Vec<Paragraph>,
    /// 未能支持或近似的语法提示（去重后的用户可读文案）。
    pub warnings: Vec<String>,
}

/// 读取 Markdown 文件并转换。文件必须是 UTF-8（允许带 BOM）。
pub fn load_paragraphs(path: &Path, font_size: f32) -> Result<MarkdownImport, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取 Markdown {path:?} 失败：{e}"))?;
    let source = String::from_utf8(bytes)
        .map_err(|_| format!("Markdown 文件不是 UTF-8 编码：{path:?}"))?;
    Ok(parse_markdown(&source, font_size))
}

/// 把 Markdown 文本转换为段落。`font_size` 是正文字号（px），用于换算首行缩进与标题字号。
pub fn parse_markdown(source: &str, font_size: f32) -> MarkdownImport {
    let font_size = if font_size.is_finite() && font_size > 0.0 { font_size } else { 36.0 };
    let source = source
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    // `\(` / `\)` / `\[` / `\]` 在 Markdown 里是反斜杠转义，pulldown 会把反斜杠吃掉，
    // 现有公式扫描器就认不出这两个定界符了。先用私有区字符占位，解析完再还原。
    let protected = source
        .replace("\\(", "\u{e000}")
        .replace("\\)", "\u{e001}")
        .replace("\\[", "\u{e002}")
        .replace("\\]", "\u{e003}");
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let parser = Parser::new_ext(&protected, options);
    let mut builder = Builder::new(font_size);
    for event in parser {
        builder.handle(event);
    }
    builder.finish()
}

fn heading_scale(level: u8) -> f32 {
    match level {
        1 => 1.6,
        2 => 1.4,
        3 => 1.25,
        _ => 1.12,
    }
}

fn heading_level_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn restore_math_delims(s: &str) -> String {
    let restored = s
        .replace('\u{e000}', "\\(")
        .replace('\u{e001}', "\\)")
        .replace('\u{e002}', "\\[")
        .replace('\u{e003}', "\\]");
    collapse_multiline_escaped_math(&restored)
}

/// 现有公式扫描器不允许公式跨行（`$…$` 与 `\(…\)` 都一样会放弃）。
/// Markdown 里 `\[` / `\(` 多行写法很常见，这里把定界符内部换行折成空格，
/// 否则会被当成普通文字原样输出。
fn collapse_multiline_escaped_math(s: &str) -> String {
    if !s.contains("\\[") && !s.contains("\\(") {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && matches!(chars.get(i + 1).copied(), Some('(' | '[')) {
            let close = if chars[i + 1] == '[' { ']' } else { ')' };
            let start = i + 2;
            let mut j = start;
            while j + 1 < chars.len() {
                if chars[j] == '\\' && chars[j + 1] == close {
                    break;
                }
                j += 1;
            }
            if j + 1 < chars.len() && chars[j] == '\\' && chars[j + 1] == close {
                out.push('\\');
                out.push(chars[i + 1]);
                for &c in &chars[start..j] {
                    out.push(if c == '\n' || c == '\r' { ' ' } else { c });
                }
                out.push('\\');
                out.push(close);
                i = j + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 把公式源码压成单行：现有扫描器拒绝跨行公式，块级公式常见多行写法。
fn single_line_math(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 单个字符在等宽近似里的显示宽度（全角/中日韩/emoji 记 2，其它记 1）。
fn char_display_width(c: char) -> usize {
    match c {
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe19}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1faff}'
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// 软换行（源码里折行）是否要补空格：中文挨中文不补，西文单词之间补一个。
fn soft_break_needs_space(prev: Option<char>, next: Option<char>) -> bool {
    let (Some(a), Some(b)) = (prev, next) else {
        return false;
    };
    if a.is_whitespace() || b.is_whitespace() {
        return false;
    }
    char_display_width(a) < 2 && char_display_width(b) < 2
}

fn image_placeholder(alt: &str) -> String {
    let label = alt.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        "［图片］".to_string()
    } else {
        format!("［图片：{label}］")
    }
}

/// 从 HTML 开始标签里取一个属性（只需支持 `alt` 这类简单属性）。
fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut search = 0usize;
    while let Some(pos) = lower[search..].find(attr) {
        let idx = search + pos;
        let before_ok = idx == 0
            || !(bytes[idx - 1].is_ascii_alphanumeric()
                || bytes[idx - 1] == b'-'
                || bytes[idx - 1] == b'_');
        if !before_ok {
            search = idx + attr.len();
            continue;
        }
        let mut j = idx + attr.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'=' {
            search = idx + attr.len();
            continue;
        }
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() {
            return None;
        }
        let quote = bytes[j];
        if quote == b'"' || quote == b'\'' {
            let start = j + 1;
            let end = lower[start..].find(quote as char).map(|p| start + p)?;
            return Some(tag[start..end].to_string());
        }
        let end = lower[j..]
            .find(|c: char| c.is_ascii_whitespace())
            .map(|p| j + p)
            .unwrap_or(tag.len());
        return Some(tag[j..end].trim_end_matches('/').to_string());
    }
    None
}

/// 表格单元格的显示宽度：普通字符按全角 2 / 半角 1 计；
/// 行内/块级公式用现有公式排版器算真实 em 宽度（源码长度与成品宽度差很多，
/// 按源码补空格会让整列错位）。
fn cell_display_width(cell: &str) -> usize {
    let chars: Vec<char> = cell.chars().collect();
    let mut width = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' {
            let display = chars.get(i + 1).copied() == Some('$');
            let delim = if display { 2 } else { 1 };
            let body_start = i + delim;
            let mut j = body_start;
            let mut close = None;
            while j + delim <= chars.len() {
                if chars[j] == '\n' {
                    break;
                }
                if chars[j] == '\\' && chars.get(j + 1).copied() == Some('$') {
                    j += 2;
                    continue;
                }
                if chars[j] == '$' {
                    let is_close = if display {
                        chars.get(j + 1).copied() == Some('$')
                    } else {
                        true
                    };
                    if is_close {
                        close = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let Some(end) = close {
                let src: String = chars[body_start..end].iter().collect();
                let units = crate::core::math_render::plan(
                    &src,
                    display,
                    None,
                    crate::core::math_render::MathFonts::global(),
                )
                .map(|plan| (plan.width * 2.0).ceil().max(2.0) as usize)
                .unwrap_or_else(|_| display_width(&src).max(1));
                width += units;
                i = end + delim;
                continue;
            }
        }
        width += char_display_width(chars[i]);
        i += 1;
    }
    width
}

fn format_cell(cell: &str, width: usize, align: Alignment) -> String {
    let w = cell_display_width(cell);
    let pad = width.saturating_sub(w);
    match align {
        Alignment::Right => format!("{}{}", " ".repeat(pad), cell),
        Alignment::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{}{}", " ".repeat(left), cell, " ".repeat(right))
        }
        _ => format!("{}{}", cell, " ".repeat(pad)),
    }
}

struct ListState {
    ordered: bool,
    next: u64,
}

struct ItemState {
    marker: String,
    prefix_used: bool,
}

struct CurPara {
    text: String,
    /// 前缀（引用 / 列表标记）的字节长度：判空只看前缀之后的内容。
    prefix_len: usize,
    /// 列表标记在 `text` 中的字节区间（任务列表标记到达时替换用）。
    bullet_span: Option<(usize, usize)>,
    /// 前缀之后是否已经有正文内容。
    has_body: bool,
    heading: Option<u8>,
    /// 引用 / 列表 / 标题都不再叠加正文首行缩进。
    zero_indent: bool,
    noindent: bool,
}

struct TableState {
    aligns: Vec<Alignment>,
    head: Vec<Vec<String>>,
    body: Vec<Vec<String>>,
    in_head: bool,
    row: Vec<String>,
    cell: String,
    in_cell: bool,
}

impl TableState {
    fn new(aligns: Vec<Alignment>) -> Self {
        Self {
            aligns,
            head: Vec::new(),
            body: Vec::new(),
            in_head: false,
            row: Vec::new(),
            cell: String::new(),
            in_cell: false,
        }
    }
}

struct Builder {
    font_size: f32,
    out: Vec<Paragraph>,
    warnings: Vec<String>,
    cur: Option<CurPara>,
    pending_soft_break: bool,
    heading: Option<u8>,
    quote_depth: usize,
    list_stack: Vec<ListState>,
    item_stack: Vec<ItemState>,
    table: Option<TableState>,
    code: Option<String>,
    image_alt: Option<String>,
    noindent_next: bool,
}

impl Builder {
    fn new(font_size: f32) -> Self {
        Self {
            font_size,
            out: Vec::new(),
            warnings: Vec::new(),
            cur: None,
            pending_soft_break: false,
            heading: None,
            quote_depth: 0,
            list_stack: Vec::new(),
            item_stack: Vec::new(),
            table: None,
            code: None,
            image_alt: None,
            noindent_next: false,
        }
    }

    fn warn_once(&mut self, msg: &str) {
        if !self.warnings.iter().any(|w| w == msg) {
            self.warnings.push(msg.to_string());
        }
    }

    fn finish(mut self) -> MarkdownImport {
        self.flush_cur();
        for p in &mut self.out {
            p.text = restore_math_delims(&p.text);
            for run in &mut p.runs {
                run.text = restore_math_delims(&run.text);
            }
        }
        MarkdownImport {
            paragraphs: self.out,
            warnings: self.warnings,
        }
    }

    fn push_paragraph(&mut self, p: Paragraph) {
        if p.text.trim().is_empty() {
            return;
        }
        self.out.push(p);
    }

    fn styled_paragraph(&mut self, text: String, align: Align, scale: f32) {
        let font_size = (self.font_size * scale * 10.0).round() / 10.0;
        let style = TextRunStyle {
            font_size: Some(font_size.max(1.0)),
            ..TextRunStyle::default()
        };
        let runs = vec![TextRun::new(text.clone(), style)];
        self.push_paragraph(Paragraph {
            text,
            align,
            first_line_indent: 0.0,
            font_family: None,
            runs,
        });
    }

    fn flush_cur(&mut self) {
        self.pending_soft_break = false;
        let Some(p) = self.cur.take() else {
            return;
        };
        let body = p.text.get(p.prefix_len.min(p.text.len())..).unwrap_or("");
        if body.trim().is_empty() {
            return;
        }
        let text = p.text.trim_end().to_string();
        let zero = p.heading.is_some() || p.zero_indent || p.noindent;
        let indent = if zero { 0.0 } else { self.font_size * BODY_INDENT_EM };
        let runs = match p.heading {
            Some(level) => {
                let scale = heading_scale(level);
                let style = TextRunStyle {
                    font_size: Some(((self.font_size * scale * 10.0).round() / 10.0).max(1.0)),
                    ..TextRunStyle::default()
                };
                vec![TextRun::new(text.clone(), style)]
            }
            None => Vec::new(),
        };
        self.push_paragraph(Paragraph {
            text,
            align: Align::Left,
            first_line_indent: indent,
            font_family: None,
            runs,
        });
    }

    fn ensure_cur(&mut self) {
        if self.cur.is_some() {
            return;
        }
        let mut prefix = "＞ ".repeat(self.quote_depth);
        let mut zero_indent = self.quote_depth > 0 || self.heading.is_some();
        let mut bullet_span = None;
        if self.item_stack.last().is_some() {
            zero_indent = true;
            let depth = self.list_stack.len();
            let item = self.item_stack.last_mut().unwrap();
            if !item.prefix_used {
                item.prefix_used = true;
                // 嵌套列表按深度缩进（一级列表不缩进）。
                prefix.push_str(&"　".repeat(depth.saturating_sub(1)));
                let start = prefix.len();
                prefix.push_str(&item.marker);
                bullet_span = Some((start, prefix.len()));
            } else {
                // 同一列表项的后续段落：按列表深度缩进，不再重复列表标记。
                prefix.push_str(&"　".repeat(depth.max(1)));
            }
        }
        let noindent = if zero_indent {
            self.noindent_next = false;
            false
        } else {
            std::mem::take(&mut self.noindent_next)
        };
        let prefix_len = prefix.len();
        self.cur = Some(CurPara {
            text: prefix,
            prefix_len,
            bullet_span,
            has_body: false,
            heading: self.heading,
            zero_indent,
            noindent,
        });
    }

    fn append_inline(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if let Some(alt) = &mut self.image_alt {
            alt.push_str(s);
            return;
        }
        if let Some(table) = &mut self.table {
            if table.in_cell {
                let add_space = if self.pending_soft_break {
                    soft_break_needs_space(table.cell.chars().last(), s.chars().next())
                } else {
                    false
                };
                self.pending_soft_break = false;
                if add_space {
                    table.cell.push(' ');
                }
                table.cell.push_str(s);
            }
            return;
        }
        if let Some(code) = &mut self.code {
            code.push_str(s);
            return;
        }
        self.ensure_cur();
        let add_space = if self.pending_soft_break {
            let prev = self.cur.as_ref().and_then(|c| c.text.chars().last());
            soft_break_needs_space(prev, s.chars().next())
        } else {
            false
        };
        self.pending_soft_break = false;
        let cur = self.cur.as_mut().unwrap();
        if add_space {
            cur.text.push(' ');
        }
        cur.text.push_str(s);
        if !s.trim().is_empty() {
            cur.has_body = true;
        }
    }

    fn append_hard_break(&mut self) {
        if let Some(alt) = &mut self.image_alt {
            alt.push(' ');
            return;
        }
        if let Some(table) = &mut self.table {
            if table.in_cell && !table.cell.ends_with(' ') {
                table.cell.push(' ');
            }
            return;
        }
        self.ensure_cur();
        self.pending_soft_break = false;
        if let Some(cur) = self.cur.as_mut() {
            if !cur.has_body {
                // 段首的 <br> 不应凭空多出一个空行。
                return;
            }
            cur.text.push('\n');
        }
    }

    fn soft_break(&mut self) {
        if let Some(alt) = &mut self.image_alt {
            alt.push(' ');
            return;
        }
        if let Some(table) = &self.table {
            if !table.in_cell {
                return;
            }
        }
        self.pending_soft_break = true;
    }

    fn set_task_marker(&mut self, checked: bool) {
        let Some(item) = self.item_stack.last_mut() else {
            return;
        };
        let marker = if checked { "[x] " } else { "[ ] " }.to_string();
        item.marker = marker.clone();
        if item.prefix_used {
            if let Some(cur) = self.cur.as_mut() {
                if let Some((start, end)) = cur.bullet_span.take() {
                    if end <= cur.text.len() {
                        cur.text.replace_range(start..end, &marker);
                        cur.prefix_len = cur.prefix_len - (end - start) + marker.len();
                    }
                }
            }
        }
    }

    fn process_html(&mut self, html: &str) {
        let mut rest = html;
        loop {
            let Some(lt) = rest.find('<') else {
                if !rest.is_empty() {
                    self.append_html_text(rest);
                }
                return;
            };
            if lt > 0 {
                self.append_html_text(&rest[..lt]);
            }
            let after = &rest[lt..];
            if after.starts_with("<!--") {
                if let Some(end) = after.find("-->") {
                    rest = &after[end + 3..];
                    continue;
                }
                return;
            }
            if let Some(gt) = after.find('>') {
                let tag = &after[1..gt];
                self.handle_html_tag(tag);
                rest = &after[gt + 1..];
            } else {
                self.append_html_text(after);
                return;
            }
        }
    }

    fn append_html_text(&mut self, raw: &str) {
        let core = raw.trim();
        if core.is_empty() {
            return;
        }
        let leading = raw.chars().next().is_some_and(char::is_whitespace);
        let trailing = raw.chars().last().is_some_and(char::is_whitespace);
        if leading {
            self.pending_soft_break = true;
        }
        let collapsed = core.split_whitespace().collect::<Vec<_>>().join(" ");
        self.append_inline(&collapsed);
        if trailing {
            self.pending_soft_break = true;
        }
    }

    fn handle_html_tag(&mut self, tag: &str) {
        let raw = tag.trim();
        if raw.is_empty() {
            return;
        }
        let inner = raw.trim_start_matches('/').trim();
        let inner = inner.trim_end_matches('/').trim();
        let name_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
        let name = inner[..name_end].to_ascii_lowercase();
        match name.as_str() {
            "br" => self.append_hard_break(),
            "p" => {
                self.flush_cur();
                self.pending_soft_break = false;
            }
            "noindent" => {
                if let Some(cur) = self.cur.as_mut() {
                    if !cur.has_body {
                        cur.noindent = true;
                    } else {
                        self.noindent_next = true;
                    }
                } else {
                    self.noindent_next = true;
                }
            }
            "newpage" => {
                self.flush_cur();
                self.pending_soft_break = false;
                self.warn_once("已忽略 <newpage>：当前版本不支持强制分页");
            }
            "img" => {
                let alt = extract_attr(inner, "alt").unwrap_or_default();
                self.append_inline(&image_placeholder(&alt));
            }
            _ => {}
        }
    }

    fn emit_code(&mut self, raw: &str) {
        let trimmed = raw.trim_end_matches('\n');
        if trimmed.trim().is_empty() {
            return;
        }
        let quote = "＞ ".repeat(self.quote_depth);
        let content = if quote.is_empty() {
            trimmed.to_string()
        } else {
            trimmed
                .split('\n')
                .map(|line| format!("{quote}{line}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.styled_paragraph(content, Align::Left, CODE_FONT_SCALE);
    }

    fn emit_table_row(&mut self, row: &[String], widths: &[usize], aligns: &[Alignment]) {
        let mut cells = Vec::with_capacity(widths.len());
        for (i, width) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            let align = aligns.get(i).copied().unwrap_or(Alignment::None);
            cells.push(format_cell(cell, *width, align));
        }
        let line = cells.join(" │ ");
        self.styled_paragraph(line, Align::Left, TABLE_FONT_SCALE);
    }

    fn emit_table(&mut self, table: TableState) {
        let ncols = table
            .head
            .iter()
            .chain(table.body.iter())
            .map(Vec::len)
            .max()
            .unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let mut rows: Vec<Vec<String>> = Vec::new();
        for row in table.head.iter().chain(table.body.iter()) {
            let mut normalized = Vec::with_capacity(ncols);
            for i in 0..ncols {
                let cell = row
                    .get(i)
                    .map(|c| c.split_whitespace().collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                normalized.push(cell);
            }
            rows.push(normalized);
        }
        let mut widths = vec![1usize; ncols];
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell_display_width(cell));
            }
        }
        let head_len = table.head.len().min(rows.len());
        for row in &rows[..head_len] {
            self.emit_table_row(row, &widths, &table.aligns);
        }
        if head_len > 0 {
            let sep = widths
                .iter()
                // 制表符 `─` 在中文手写字体里约一字宽（2 个显示单位）。
                .map(|w| "─".repeat((*w).max(1).div_ceil(2)))
                .collect::<Vec<_>>()
                .join("─┼─");
            self.styled_paragraph(sep, Align::Left, TABLE_FONT_SCALE);
        }
        for row in &rows[head_len..] {
            self.emit_table_row(row, &widths, &table.aligns);
        }
    }

    fn emit_rule(&mut self) {
        self.styled_paragraph("────────".to_string(), Align::Center, 1.0);
    }

    fn handle(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    self.flush_cur();
                }
                Tag::Heading { level, .. } => {
                    self.flush_cur();
                    self.heading = Some(heading_level_number(level));
                }
                Tag::BlockQuote(_) => {
                    self.flush_cur();
                    self.quote_depth += 1;
                }
                Tag::CodeBlock(CodeBlockKind::Fenced(_)) | Tag::CodeBlock(CodeBlockKind::Indented) => {
                    self.flush_cur();
                    self.pending_soft_break = false;
                    self.noindent_next = false;
                    self.code = Some(String::new());
                }
                Tag::List(start) => {
                    self.flush_cur();
                    self.list_stack.push(ListState {
                        ordered: start.is_some(),
                        next: start.unwrap_or(1),
                    });
                }
                Tag::Item => {
                    self.flush_cur();
                    let marker = match self.list_stack.last_mut() {
                        Some(list) if list.ordered => {
                            let marker = format!("{}. ", list.next);
                            list.next += 1;
                            marker
                        }
                        _ => "· ".to_string(),
                    };
                    self.item_stack.push(ItemState {
                        marker,
                        prefix_used: false,
                    });
                }
                Tag::Table(aligns) => {
                    self.flush_cur();
                    self.pending_soft_break = false;
                    self.noindent_next = false;
                    self.table = Some(TableState::new(aligns));
                }
                Tag::TableHead => {
                    if let Some(t) = self.table.as_mut() {
                        t.in_head = true;
                    }
                }
                Tag::TableRow => {
                    if let Some(t) = self.table.as_mut() {
                        t.row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(t) = self.table.as_mut() {
                        t.cell.clear();
                        t.in_cell = true;
                    }
                    self.pending_soft_break = false;
                }
                Tag::Image { .. } => {
                    self.image_alt = Some(String::new());
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => self.flush_cur(),
                TagEnd::Heading(_) => {
                    self.flush_cur();
                    self.heading = None;
                }
                TagEnd::BlockQuote(_) => {
                    self.flush_cur();
                    self.quote_depth = self.quote_depth.saturating_sub(1);
                }
                TagEnd::CodeBlock => {
                    if let Some(raw) = self.code.take() {
                        self.emit_code(&raw);
                    }
                }
                TagEnd::List(_) => {
                    self.flush_cur();
                    self.list_stack.pop();
                }
                TagEnd::Item => {
                    self.flush_cur();
                    self.item_stack.pop();
                }
                TagEnd::TableHead => {
                    if let Some(t) = self.table.as_mut() {
                        // pulldown 的表头单元格直接挂在 TableHead 下（没有 TableRow）。
                        if !t.row.is_empty() {
                            let row = std::mem::take(&mut t.row);
                            t.head.push(row);
                        }
                        t.in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(t) = self.table.as_mut() {
                        let row = std::mem::take(&mut t.row);
                        if t.in_head {
                            t.head.push(row);
                        } else {
                            t.body.push(row);
                        }
                    }
                }
                TagEnd::TableCell => {
                    if let Some(t) = self.table.as_mut() {
                        t.in_cell = false;
                        let cell = t.cell.trim().to_string();
                        t.cell.clear();
                        t.row.push(cell);
                    }
                    self.pending_soft_break = false;
                }
                TagEnd::Table => {
                    if let Some(t) = self.table.take() {
                        self.emit_table(t);
                    }
                }
                TagEnd::Image => {
                    if let Some(alt) = self.image_alt.take() {
                        self.append_inline(&image_placeholder(&alt));
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(code) = self.code.as_mut() {
                    code.push_str(&text);
                } else if let Some(alt) = self.image_alt.as_mut() {
                    alt.push_str(&text);
                } else {
                    self.append_inline(&text);
                }
            }
            Event::Code(code) => {
                if let Some(alt) = self.image_alt.as_mut() {
                    alt.push_str(&code);
                } else {
                    self.append_inline(&code);
                }
            }
            Event::InlineMath(src) => {
                let src = single_line_math(&src);
                if !src.is_empty() {
                    let s = format!("${src}$");
                    self.append_inline(&s);
                }
            }
            Event::DisplayMath(src) => {
                let src = single_line_math(&src);
                if !src.is_empty() {
                    let s = format!("$${src}$$");
                    if self.image_alt.is_some()
                        || self.table.as_ref().is_some_and(|t| t.in_cell)
                    {
                        self.append_inline(&s);
                    } else {
                        self.flush_cur();
                        self.noindent_next = false;
                        self.push_paragraph(Paragraph {
                            text: s,
                            align: Align::Center,
                            first_line_indent: 0.0,
                            font_family: None,
                            runs: Vec::new(),
                        });
                    }
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if self.image_alt.is_none() {
                    self.process_html(&html);
                }
            }
            Event::SoftBreak => self.soft_break(),
            Event::HardBreak => self.append_hard_break(),
            Event::Rule => {
                self.flush_cur();
                self.noindent_next = false;
                self.emit_rule();
            }
            Event::TaskListMarker(checked) => self.set_task_marker(checked),
            Event::FootnoteReference(name) => {
                self.append_inline(&format!("[^{name}]"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(mi: &MarkdownImport) -> Vec<String> {
        mi.paragraphs.iter().map(|p| p.text.clone()).collect()
    }

    #[test]
    fn headings_paragraphs_quotes_and_lists() {
        let md = "\
# 标题一

## 标题二

正文第一段。
续行接在后面。

> 引用一段
> 引用第二行

- 第一项
- 第二项
  - 嵌套项

3. 第三
4. 第四
";
        let mi = parse_markdown(md, 40.0);
        assert!(mi.warnings.is_empty(), "warnings: {:?}", mi.warnings);
        let t = texts(&mi);
        assert_eq!(t[0], "标题一");
        assert_eq!(
            mi.paragraphs[0].runs[0].style.font_size,
            Some(64.0),
            "H1 字号 = 正文 × 1.6"
        );
        assert_eq!(mi.paragraphs[1].runs[0].style.font_size, Some(56.0), "H2 字号 = 正文 × 1.4");
        assert_eq!(t[2], "正文第一段。续行接在后面。", "中文软换行不加空格");
        assert_eq!(mi.paragraphs[2].first_line_indent, 80.0, "正文首行缩进 2em");
        assert_eq!(t[3], "＞ 引用一段引用第二行");
        assert_eq!(mi.paragraphs[3].first_line_indent, 0.0, "引用不叠加缩进");
        assert_eq!(t[4], "· 第一项");
        assert_eq!(t[5], "· 第二项");
        assert_eq!(t[6], "　· 嵌套项");
        assert_eq!(t[7], "3. 第三");
        assert_eq!(t[8], "4. 第四");
        assert_eq!(mi.paragraphs[4].first_line_indent, 0.0, "列表不叠加缩进");
    }

    #[test]
    fn code_blocks_and_inline_code_keep_literal_text() {
        let md = "行内 `a*b*c` 代码。\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n";
        let mi = parse_markdown(md, 36.0);
        let t = texts(&mi);
        assert_eq!(t[0], "行内 a*b*c 代码。");
        assert_eq!(t[1], "fn main() {\n    println!(\"hi\");\n}");
        assert!(mi.paragraphs[1].runs[0].style.font_size.unwrap() < 36.0);
        assert_eq!(mi.paragraphs[1].first_line_indent, 0.0);
    }

    #[test]
    fn formulas_keep_delimiters_and_display_math_is_centered() {
        let md = "质能方程 $E=mc^2$，以及 \\(a+b\\)。\n\n$$\n\\frac{a}{b}\n$$\n";
        let mi = parse_markdown(md, 36.0);
        let t = texts(&mi);
        assert!(t[0].contains("$E=mc^2$"), "{:?}", t[0]);
        assert!(t[0].contains("\\(a+b\\)"), "{:?}", t[0]);
        assert_eq!(t[1], "$$\\frac{a}{b}$$", "块级公式必须压成单行，现有扫描器拒绝跨行公式");
        assert!(
            crate::core::math_scan::contains_math(&t[1]),
            "块级公式应能被现有公式扫描器识别"
        );
        assert!(
            crate::core::math_scan::contains_math(&t[0]),
            "行内公式应能被现有公式扫描器识别：{:?}",
            t[0]
        );
        assert_eq!(mi.paragraphs[1].align, Align::Center);
        assert_eq!(mi.paragraphs[1].first_line_indent, 0.0);
    }

    #[test]
    fn multiline_escaped_display_math_is_collapsed_to_one_line() {
        let md = "\\[\na+b \\\\\nc+d\n\\]\n";
        let mi = parse_markdown(md, 30.0);
        let t = texts(&mi);
        // Markdown 自己会把 `\\` 转义成 `\`；用 $$…$$ 写多行公式时源码不受影响。
        assert_eq!(t, vec!["\\[ a+b \\ c+d \\]"]);
        assert!(crate::core::math_scan::contains_math(&t[0]));
    }

    #[test]
    fn tables_keep_columns_and_inline_math() {
        let md = "\
| 次数 | 摆长 $l$ | 周期 |
| ---: | :---: | :--- |
| 1 | 0.500 | 1.421 |
| 12 | 0.55 | 1.49 |
";
        let mi = parse_markdown(md, 30.0);
        let t = texts(&mi);
        // 表头 + 分隔线 + 2 行数据
        assert_eq!(t.len(), 4, "{t:?}");
        assert!(t[0].contains("次数") && t[0].contains("摆长 $l$") && t[0].contains("周期"));
        assert!(t[1].contains('┼'), "应有表头分隔线：{}", t[1]);
        assert!(t[2].trim_start().starts_with('1') && t[2].contains("0.500"));
        assert!(t[3].trim_start().starts_with("12") && t[3].contains("0.55"));
        assert_eq!(mi.paragraphs[0].first_line_indent, 0.0);
        // 数字列右对齐：较短数字左侧补空格，使各行尾字符对齐
        let col = |line: &str, idx: usize| line.split(" │ ").nth(idx).unwrap().to_string();
        assert_eq!(col(&t[2], 0).chars().count(), col(&t[3], 0).chars().count());
        assert!(
            col(&t[2], 0).starts_with("   1"),
            "右对齐列应从左侧补空格：{:?}",
            col(&t[2], 0)
        );
        assert_eq!(mi.paragraphs[0].runs[0].style.font_size, Some(27.0));
    }

    #[test]
    fn images_links_and_basic_html() {
        let md = "\
![装置图](fig/a.png) 与 [链接文字](https://example.com)。

<br>第二行<br/>

<noindent>这一段不缩进。<br>仍然不缩进。

<p>这是新的一段。</p>

<newpage>

<img src=\"x.png\" alt=\"照片\">
";
        let mi = parse_markdown(md, 36.0);
        let t = texts(&mi);
        assert_eq!(t[0], "［图片：装置图］ 与 链接文字。");
        assert_eq!(t[1], "第二行");
        assert_eq!(t[2], "这一段不缩进。\n仍然不缩进。");
        assert_eq!(mi.paragraphs[2].first_line_indent, 0.0, "<noindent> 生效");
        assert_eq!(t[3], "这是新的一段。");
        assert_eq!(t[4], "［图片：照片］");
        assert_eq!(
            mi.warnings,
            vec!["已忽略 <newpage>：当前版本不支持强制分页".to_string()]
        );
        // <noindent> 之后的新段落恢复正常缩进
        let md2 = "<noindent>第一段\n\n第二段\n";
        let mi2 = parse_markdown(md2, 36.0);
        assert_eq!(mi2.paragraphs[0].first_line_indent, 0.0);
        assert_eq!(mi2.paragraphs[1].first_line_indent, 72.0);
    }

    #[test]
    fn task_lists_footnote_style_and_empty_input() {
        let md = "- [ ] 未完成\n- [x] 已完成\n";
        let mi = parse_markdown(md, 30.0);
        assert_eq!(texts(&mi), vec!["[ ] 未完成", "[x] 已完成"]);
        let empty = parse_markdown("  \n\n", 30.0);
        assert!(empty.paragraphs.is_empty());
        // BOM / CRLF
        let mi = parse_markdown("\u{feff}# 题目\r\n\r\n正文\r\n", 30.0);
        assert_eq!(texts(&mi), vec!["题目", "正文"]);
    }

    #[test]
    fn latin_soft_break_keeps_space() {
        let mi = parse_markdown("hello\nworld\n", 30.0);
        assert_eq!(texts(&mi), vec!["hello world"]);
    }

    #[test]
    fn loose_task_list_and_continuation_paragraphs() {
        let md = "- [ ] 未完成\n\n  继续写\n\n- [x] 已完成\n";
        let mi = parse_markdown(md, 30.0);
        assert_eq!(texts(&mi), vec!["[ ] 未完成", "　继续写", "[x] 已完成"]);
    }
}
