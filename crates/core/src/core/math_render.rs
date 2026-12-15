//! LaTeX 公式的规划（parse + layout）与绘制（三层符号来源）。
//!
//! 对应 `docs/superpowers/specs/2026-12-04-latex-formula-design.md` §5.4：
//!
//! - **规划**：RaTeX 解析 → 顶层断点折行 → `DisplayList`（em 单位）→ 超宽缩小；
//! - **绘制**：结构件走手绘笔画（`shapes::PenStroke`），字母数字走手写字体，
//!   兜底符号走内置 KaTeX 字体。
//!
//! 坐标约定：`DisplayList` 的 y 向下、原点在左上、基线在 `y = height`；
//! 绘制时统一换算到页面像素的基线坐标。

use std::collections::HashMap;
use std::sync::OnceLock;

use ratex_font::FontId;
use ratex_layout::{layout, to_display_list, validate_layout, LayoutBox, LayoutOptions};
use ratex_parser::parse;
use ratex_parser::parse_node::{AtomFamily, ParseNode};
use ratex_types::display_item::{DisplayItem, DisplayList};
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;

use crate::core::font::FontFace;
use crate::core::shapes::{self, BraceSide, PenStroke, StrokeStyle};

/// 公式源码长度上限（字节）。
const MAX_SRC_BYTES: usize = 2000;
/// 单个公式的宽 / 高 / 深上限（em）：`\rule{10000em}` 这类输入 RaTeX 照单全收。
const MAX_WIDTH_EM: f64 = 200.0;
const MAX_HEIGHT_EM: f64 = 50.0;
/// 自动缩小下限。
const MIN_SCALE: f64 = 0.6;
/// 折行后的行间距（em）。
const ROW_GAP_EM: f64 = 0.15;
/// 结构件的几何抖动（图形默认抖动约 2.2 的 0.4 倍）。
const STRUCT_JITTER: f32 = 0.9;
/// 结构件线宽：公式里 = 0.05 em，下限 1.6 px（预览是降采样渲染，细线会断）。
const STROKE_EM: f32 = 0.05;
const STROKE_MIN_PX: f32 = 1.6;
/// 覆盖率二值化阈值：比字形的 0.5 低，细笔画不会被抗锯齿冲淡成断线。
const STROKE_THRESHOLD: f32 = 0.35;

/// KaTeX 字体名（`FontId::parse` 的字符串形态，不带 `KaTeX_` 前缀与 `.ttf`）。
const KATEX_FONT_NAMES: &[&str] = &[
    "AMS-Regular",
    "Caligraphic-Bold",
    "Caligraphic-Regular",
    "Fraktur-Bold",
    "Fraktur-Regular",
    "Main-Bold",
    "Main-BoldItalic",
    "Main-Italic",
    "Main-Regular",
    "Math-BoldItalic",
    "Math-Italic",
    "SansSerif-Bold",
    "SansSerif-Italic",
    "SansSerif-Regular",
    "Script-Regular",
    "Size1-Regular",
    "Size2-Regular",
    "Size3-Regular",
    "Size4-Regular",
    "Typewriter-Regular",
];

/// 窄重音（T2 结构件）：`\bar` `\hat` `\tilde` `\dot` `\ddot` 等。
fn is_accent_code(code: u32) -> bool {
    matches!(
        code,
        0x02C9 | 0x00AF | 0x005E | 0x007E | 0x02DC | 0x02D9 | 0x00A8 | 0x20D7 | 0x20DB
    )
}

/// 定界符：只有"本式含伸缩括号"或手写字体缺字时才手绘。
fn is_delimiter_code(code: u32) -> bool {
    matches!(
        char::from_u32(code),
        Some('(' | ')' | '[' | ']' | '|' | '‖' | '⟨' | '⟩' | '⌊' | '⌋' | '⌈' | '⌉')
    )
}

/// 结构件（T2）：不需要字体、直接手绘的字符。
fn is_structural_code(code: u32) -> bool {
    is_accent_code(code)
        || is_delimiter_code(code)
        || matches!(
            char::from_u32(code),
            Some('√' | '∑' | '∏' | '∫' | '∮' | '⋃' | '⋂' | '{' | '}')
        )
}

fn is_size_font(font: &str) -> bool {
    matches!(
        font,
        "Size1-Regular" | "Size2-Regular" | "Size3-Regular" | "Size4-Regular"
    )
}

/// 20 个内置 KaTeX 字体（`FontFace::from_bytes`），全局只建一次。
pub struct MathFonts {
    faces: HashMap<&'static str, FontFace>,
}

impl MathFonts {
    pub fn global() -> &'static MathFonts {
        static FONTS: OnceLock<MathFonts> = OnceLock::new();
        FONTS.get_or_init(MathFonts::load)
    }

    fn load() -> Self {
        let mut faces = HashMap::new();
        for name in KATEX_FONT_NAMES {
            let file = format!("KaTeX_{name}.ttf");
            // `ttf_bytes` 对内置字体返回 `Cow::Borrowed(&'static [u8])`；
            // `FontArc::try_from_slice` 要求数据活到程序结束，零拷贝。
            if let Some(std::borrow::Cow::Borrowed(bytes)) = ratex_katex_fonts::ttf_bytes(&file) {
                if let Ok(face) = FontFace::from_bytes(bytes, 1.0, name) {
                    faces.insert(*name, face);
                }
            }
        }
        Self { faces }
    }

    fn face(&self, name: &str) -> Option<&FontFace> {
        self.faces.get(name)
    }

    /// 字形在 1 em 字号下的推进宽度（em）。单测用它钉死 upem 归一化。
    pub fn advance_em(&self, font: &str, ch: char) -> f64 {
        self.face(font)
            .map(|f| f64::from(f.glyph_width(ch, 100.0)) / 100.0)
            .unwrap_or(0.0)
    }
}

/// 规划失败的原因。
#[derive(Debug, Clone, PartialEq)]
pub enum MathError {
    /// RaTeX 报的语法错误（原文）+ 出错位置（字节偏移）
    Parse(String, Option<usize>),
    /// 超过尺寸 / 长度上限
    TooLarge(String),
    /// `validate_layout` 失败（RaTeX 自己的资源上限）
    Layout(String),
}

/// 非致命提示。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MathNote {
    /// 已折行
    Wrapped,
    /// 已自动缩小（系数）
    Scaled(f64),
    /// 缩到下限仍放不下
    Overflow,
}

impl MathNote {
    pub fn text(&self) -> String {
        match self {
            MathNote::Wrapped => "公式太长，已自动折行".to_string(),
            MathNote::Scaled(s) => format!("公式太宽，已缩到 {:.0}%", s * 100.0),
            MathNote::Overflow => "公式太宽，已折行并缩到 60% 仍放不下，建议拆成几条".to_string(),
        }
    }
}

/// 一次规划的结果。尺寸单位为 em；`width/height/depth` 已含缩小系数。
#[derive(Debug, Clone)]
pub struct FormulaPlan {
    /// 公式源码（重新规划 / 诊断用）
    pub src: String,
    /// 独立公式（Display 样式）
    pub display: bool,
    pub width: f64,
    pub height: f64,
    pub depth: f64,
    pub rows: Vec<DisplayList>,
    pub row_dx: Vec<f64>,
    pub row_base: Vec<f64>,
    pub scale: f64,
    /// 本式是否含伸缩定界符（`\left…\right`、矩阵、方程组、`\binom` 等）。
    pub stretchy_delim: bool,
    pub notes: Vec<MathNote>,
}

/// 规划：`avail_em` = 可用宽度（em）；`None` = 按自然宽度排。
pub fn plan(
    src: &str,
    display: bool,
    avail_em: Option<f64>,
    _fonts: &MathFonts,
) -> Result<FormulaPlan, MathError> {
    let src = src.trim();
    if src.is_empty() {
        return Err(MathError::Parse("公式内容为空".to_string(), None));
    }
    if src.len() > MAX_SRC_BYTES {
        return Err(MathError::TooLarge(format!(
            "公式源码超过 {MAX_SRC_BYTES} 字节"
        )));
    }

    let ast = parse(src).map_err(|e| MathError::Parse(e.message, e.loc.map(|l| l.start)))?;
    let opts = options(display);

    let root = layout(&ast, &opts);
    if !root.width.is_finite() || !root.height.is_finite() || !root.depth.is_finite() {
        return Err(MathError::TooLarge("公式尺寸异常（非有限值）".to_string()));
    }
    if root.width > MAX_WIDTH_EM || root.height > MAX_HEIGHT_EM || root.depth > MAX_HEIGHT_EM {
        return Err(MathError::TooLarge(format!(
            "公式尺寸超限（{:.0}×{:.0} em，上限 {MAX_WIDTH_EM}×{MAX_HEIGHT_EM}）",
            root.width,
            root.height + root.depth
        )));
    }

    let mut notes = Vec::new();
    let mut avail = avail_em.filter(|a| a.is_finite() && *a > 0.0);
    if let Some(a) = avail {
        if root.width <= a + 1e-9 {
            avail = None; // 放得下：按自然宽度排
        }
    }

    let (row_nodes, row_dx) = match avail {
        Some(a) => {
            notes.push(MathNote::Wrapped);
            build_rows(&ast, &opts, a)
        }
        None => (vec![ast], vec![0.0]),
    };

    let boxes: Vec<LayoutBox> = row_nodes.iter().map(|nodes| layout(nodes, &opts)).collect();
    for b in &boxes {
        if let Err(e) = validate_layout(b) {
            return Err(MathError::Layout(e));
        }
    }
    let rows: Vec<DisplayList> = boxes.iter().map(to_display_list).collect();

    let mut row_base = vec![0.0; rows.len()];
    for k in 1..rows.len() {
        row_base[k] = row_base[k - 1] + rows[k - 1].depth + rows[k].height + ROW_GAP_EM;
    }

    let mut width: f64 = 0.0;
    let mut height: f64 = 0.0;
    let mut depth: f64 = 0.0;
    for (k, row) in rows.iter().enumerate() {
        width = width.max(row_dx[k] + row.width);
        // 每个 DisplayList 的坐标是"本行左上角为原点、基线在 y = height"，
        // 折行后的行基线在 row_base[k]，所以整式的上下沿要各自换算，
        // 不能简单拿 row.height / row.depth 相加（多行时会把高度算大一倍）。
        height = height.max(row.height - row_base[k]);
        depth = depth.max(row_base[k] + row.depth);
    }
    depth = depth.max(0.0);

    let mut scale = 1.0;
    if let Some(a) = avail {
        if width > a + 1e-9 {
            scale = (a / width).clamp(MIN_SCALE, 1.0);
            notes.push(MathNote::Scaled(scale));
            if width * scale > a + 1e-9 {
                notes.push(MathNote::Overflow);
            }
        }
    }

    // 一致性规则（§2.2 / R2）：本式里只要出现被拉高的定界符（`\left…\right`、
    // 矩阵、方程组、`\binom` 都由 Size1~Size4 字体出字形），就算"含伸缩定界符"。
    // 普通 `( )` 走 Main-Regular，不会误触发——规划阶段一次线性扫描，成本可忽略。
    let stretchy_delim = rows.iter().any(|row| {
        row.items.iter().any(|item| match item {
            DisplayItem::GlyphPath { font, .. } => is_size_font(font),
            _ => false,
        })
    });

    Ok(FormulaPlan {
        src: src.to_string(),
        display,
        width: width * scale,
        height: height * scale,
        depth: depth * scale,
        rows,
        row_dx,
        row_base,
        scale,
        stretchy_delim,
        notes,
    })
}

fn options(display: bool) -> LayoutOptions {
    LayoutOptions {
        style: if display { MathStyle::Display } else { MathStyle::Text },
        ..Default::default()
    }
}

/// 顶层断点 + 装行（附录 C.1）。返回每行的节点与续行左端偏移（em）。
fn build_rows(nodes: &[ParseNode], opts: &LayoutOptions, avail: f64) -> (Vec<Vec<ParseNode>>, Vec<f64>) {
    if nodes.len() <= 1 {
        return (vec![nodes.to_vec()], vec![0.0]);
    }
    // ① 找断点：关系符前、二元运算符前（且前面是操作数）
    let mut breaks = Vec::new();
    for i in 1..nodes.len() {
        let family = match &nodes[i] {
            ParseNode::Atom { family, .. } => Some(*family),
            _ => None,
        };
        let is_break = match family {
            Some(AtomFamily::Rel) => true,
            Some(AtomFamily::Bin) => is_operand(&nodes[i - 1]),
            _ => false,
        };
        if is_break {
            breaks.push(i);
        }
    }
    if breaks.is_empty() {
        return (vec![nodes.to_vec()], vec![0.0]);
    }

    // ② 切段（每段连同它开头的运算符）
    let mut segments: Vec<&[ParseNode]> = Vec::new();
    let mut start = 0usize;
    for &b in &breaks {
        if b > start {
            segments.push(&nodes[start..b]);
        }
        start = b;
    }
    if start < nodes.len() {
        segments.push(&nodes[start..]);
    }
    if segments.len() <= 1 {
        return (vec![nodes.to_vec()], vec![0.0]);
    }
    let widths: Vec<f64> = segments.iter().map(|s| layout(s, opts).width).collect();

    // ③ 装首行
    let mut rows_nodes: Vec<Vec<ParseNode>> = Vec::new();
    let mut seg_idx = 0usize;
    let mut first_row_width = 0.0;
    let mut first_row_end = 0usize;
    while seg_idx < segments.len() {
        let w = widths[seg_idx];
        if seg_idx > 0 && first_row_width + w > avail + 1e-9 {
            break;
        }
        first_row_width += w;
        first_row_end = seg_idx + 1;
        seg_idx += 1;
    }
    let first_nodes: Vec<ParseNode> = segments[..first_row_end].iter().flat_map(|s| s.iter().cloned()).collect();
    rows_nodes.push(first_nodes);

    // 对齐列：首行第一个顶层关系符的右端；没有关系符则取首个断点前那一段的宽度
    let mut align = widths[0];
    for i in 0..rows_nodes[0].len() {
        if let ParseNode::Atom { family: AtomFamily::Rel, .. } = &rows_nodes[0][i] {
            align = layout(&rows_nodes[0][..=i], opts).width;
            break;
        }
    }
    let align = align.min(avail * 0.4).max(0.0);
    let cont_avail = (avail - align).max(avail * 0.3);

    // ④ 装续行
    while seg_idx < segments.len() {
        let mut w = 0.0;
        let mut row: Vec<ParseNode> = Vec::new();
        while seg_idx < segments.len() {
            let sw = widths[seg_idx];
            if !row.is_empty() && w + sw > cont_avail + 1e-9 {
                break;
            }
            w += sw;
            row.extend(segments[seg_idx].iter().cloned());
            seg_idx += 1;
        }
        rows_nodes.push(row);
    }

    let mut dx = vec![0.0; rows_nodes.len()];
    for d in dx.iter_mut().skip(1) {
        *d = align;
    }
    (rows_nodes, dx)
}

fn is_operand(node: &ParseNode) -> bool {
    match node {
        ParseNode::Atom { family, .. } => matches!(
            family,
            AtomFamily::Close | AtomFamily::Inner | AtomFamily::Punct
        ),
        // 普通字符 / 重音在 KaTeX 的类别表里是 Ord
        ParseNode::MathOrd { .. } | ParseNode::TextOrd { .. } | ParseNode::Accent { .. } => true,
        // `\left…\right` 在 AST 里是单个节点，类别按 Close 处理
        ParseNode::LeftRight { .. } => true,
        _ => false,
    }
}

/// 诊断信息中文化。
pub fn friendly_error(err: &MathError) -> String {
    match err {
        MathError::Parse(raw, loc) => {
            let base = match raw.as_str() {
                s if s.contains("Unexpected end of input in a macro argument")
                    || s.contains("Expected '}'") && s.contains("EOF") =>
                {
                    "缺少右花括号 `}`"
                }
                s if s.starts_with("Undefined control sequence") => return format!("不认识的命令（{s}）"),
                s if s.starts_with("Expected group after") => "`^` / `_` 后面缺少内容",
                s if s.contains("Expected '\\right'") => "`\\left` 没有对应的 `\\right`",
                s if s.contains("Expected & or \\\\ or \\cr or \\end") => "环境缺少 `\\end{…}`",
                s if s.contains("Expected 'EOF', got '\\end'") => "多余的 `\\end`",
                s if s.contains("Expected 'EOF', got '}'") => "多余的 `}`",
                s if s.contains("Recursion limit exceeded") => "公式嵌套太深",
                s if s.contains("\\middle must be within") => "`\\middle` 必须在 `\\left` 和 `\\right` 之间",
                _ => return format!("公式语法有误（{raw}）"),
            };
            match loc {
                Some(pos) => format!("{base}（位置 {pos}）"),
                None => base.to_string(),
            }
        }
        MathError::TooLarge(msg) => msg.clone(),
        MathError::Layout(msg) => format!("公式过于复杂（{msg}）"),
    }
}

/// 绘制上下文。
pub struct DrawCtx<'a> {
    /// 该处的手写字体
    pub hand: &'a FontFace,
    pub fonts: &'a MathFonts,
    /// 1 em 的像素数（该处字号）
    pub em: f32,
    /// 手绘笔画的种子来源
    pub pen_seed: u64,
    /// 打印体：笔画不画抖动
    pub steady: bool,
}

/// 绘制到掩码。`(origin_x, baseline_y)` = 公式的基线左端。
#[allow(clippy::too_many_arguments)]
pub fn draw(
    plan: &FormulaPlan,
    ctx: &DrawCtx<'_>,
    origin_x: f32,
    baseline_y: f32,
    mask: &mut [bool],
    width: usize,
    height: usize,
) {
    if width == 0 || height == 0 || mask.len() < width * height {
        return;
    }
    let em = ctx.em.max(1.0);
    let s = f64::from(em) * plan.scale;
    for (r, row) in plan.rows.iter().enumerate() {
        let dx = plan.row_dx.get(r).copied().unwrap_or(0.0);
        let base = plan.row_base.get(r).copied().unwrap_or(0.0);
        for item in &row.items {
            let px = f64::from(origin_x) + (item_x(item) + dx) * s;
            let py = f64::from(baseline_y) + (base + item_y(item) - row.height) * s;
            match item {
                DisplayItem::Line { width: w, thickness, .. } => {
                    let left = px;
                    let right = px + w * s;
                    let pad = 0.02 * s;
                    let th = (thickness * s).max(f64::from(STROKE_MIN_PX)) as f32;
                    paint(
                        &[PenStroke::Line {
                            x1: (left + pad) as f32,
                            y1: py as f32,
                            x2: (right - pad) as f32,
                            y2: py as f32,
                        }],
                        th,
                        ctx,
                        seed_of(ctx, px, py),
                        mask,
                        width,
                        height,
                    );
                }
                DisplayItem::GlyphPath { scale: glyph_scale, font, char_code, .. } => {
                    draw_glyph(
                        plan,
                        ctx,
                        font.as_str(),
                        *char_code,
                        *glyph_scale,
                        px,
                        py,
                        s,
                        mask,
                        width,
                        height,
                    );
                }
                DisplayItem::Rect { width: w, height: h, .. } => {
                    let th = f64::from(STROKE_MIN_PX) as f32;
                    let strokes = if w >= h {
                        vec![PenStroke::Line {
                            x1: px as f32,
                            y1: (py + h * s * 0.5) as f32,
                            x2: (px + w * s) as f32,
                            y2: (py + h * s * 0.5) as f32,
                        }]
                    } else {
                        vec![PenStroke::Line {
                            x1: (px + w * s * 0.5) as f32,
                            y1: py as f32,
                            x2: (px + w * s * 0.5) as f32,
                            y2: (py + h * s) as f32,
                        }]
                    };
                    paint(&strokes, th, ctx, seed_of(ctx, px, py), mask, width, height);
                }
                DisplayItem::Path { commands, fill, .. } => {
                    let pts = flatten_path(commands, px, py, s);
                    if pts.len() < 2 {
                        continue;
                    }
                    draw_math_path(&pts, *fill, ctx, seed_of(ctx, px, py), mask, width, height);
                }
            }
        }
    }
}

/// 单条公式 → 掩码（公式对话框的实时预览用）。
///
/// 返回 `(宽, 高, 掩码, 提示)`；四周留 0.25 em 边距。白底上色由调用方完成。
pub fn render_source_mask(
    src: &str,
    display: bool,
    hand: &FontFace,
    font_size: f32,
    steady: bool,
) -> Result<(usize, usize, Vec<bool>, Vec<MathNote>), MathError> {
    let fonts = MathFonts::global();
    let plan = plan(src, display, None, fonts)?;
    let em = font_size.max(1.0);
    let pad = (em * 0.25).max(4.0);
    let width = ((plan.width as f32 * em) + pad * 2.0).ceil().max(1.0) as usize;
    let height = (((plan.height + plan.depth) as f32 * em) + pad * 2.0)
        .ceil()
        .max(1.0) as usize;
    let mut mask = vec![false; width * height];
    let ctx = DrawCtx {
        hand,
        fonts,
        em,
        pen_seed: 0x6D61_7468_5F70_7265,
        steady,
    };
    let baseline = pad + plan.height as f32 * em;
    draw(&plan, &ctx, pad, baseline, &mut mask, width, height);
    Ok((width, height, mask, plan.notes))
}

fn item_x(item: &DisplayItem) -> f64 {    match item {
        DisplayItem::GlyphPath { x, .. }
        | DisplayItem::Line { x, .. }
        | DisplayItem::Rect { x, .. }
        | DisplayItem::Path { x, .. } => *x,
    }
}

fn item_y(item: &DisplayItem) -> f64 {
    match item {
        DisplayItem::GlyphPath { y, .. }
        | DisplayItem::Line { y, .. }
        | DisplayItem::Rect { y, .. }
        | DisplayItem::Path { y, .. } => *y,
    }
}

fn seed_of(ctx: &DrawCtx<'_>, px: f64, py: f64) -> u64 {
    let mut h = ctx.pen_seed ^ (px.to_bits().rotate_left(17)) ^ py.to_bits();
    h ^= h >> 29;
    h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 31)
}

/// 一枚字形（T1/T2/T3 三层判定）。
#[allow(clippy::too_many_arguments)]
fn draw_glyph(
    plan: &FormulaPlan,
    ctx: &DrawCtx<'_>,
    font: &str,
    code: u32,
    glyph_scale: f64,
    px: f64,
    py: f64,
    s: f64,
    mask: &mut [bool],
    width: usize,
    height: usize,
) {
    let Some(ch) = char::from_u32(code) else {
        return;
    };
    let metrics = FontId::parse(font).and_then(|id| ratex_font::get_char_metrics(id, code));
    let hand = ctx.hand;
    let gs = glyph_scale;
    let structural = is_size_font(font)
        || is_structural_code(code)
            && (!is_delimiter_code(code)
                || plan.stretchy_delim
                || !hand.has_glyph(ch));

    if structural {
        let box_w = metrics.as_ref().map(|m| m.width).unwrap_or(0.5) * s * gs;
        let box_h = metrics.as_ref().map(|m| m.height).unwrap_or(0.7) * s * gs;
        let box_d = metrics.as_ref().map(|m| m.depth).unwrap_or(0.0) * s * gs;
        let th = (f64::from(ctx.em) * f64::from(STROKE_EM) * plan.scale).max(f64::from(STROKE_MIN_PX)) as f32;
        let strokes = if is_accent_code(code) {
            accent_strokes(code, px, py, (f64::from(ctx.em) * gs) as f32)
        } else {
            delimiter_strokes(ch, px, py, box_w, box_h, box_d, f64::from(ctx.em) * plan.scale)
        };
        if let Some(strokes) = strokes {
            paint(&strokes, th, ctx, seed_of(ctx, px, py), mask, width, height);
            return;
        }
        // 结构件画法缺失时退回 KaTeX 字形，避免整枚符号消失
    }

    // 等价替换：缺字、或手写字形明显超出 KaTeX 预留框时换成半角等价字符
    let mut render_ch = ch;
    let reserved_em = metrics.as_ref().map(|m| m.width).unwrap_or(0.0);
    let hand_em = f64::from(hand.glyph_width(ch, ctx.em)) / f64::from(ctx.em);
    let too_wide = reserved_em > 0.0 && hand_em > reserved_em * 1.25;
    if (too_wide || !hand.has_glyph(ch)) && font != "CJK-Regular" {
        if let Some(alt) = equivalence(ch) {
            if hand.has_glyph(alt) {
                render_ch = alt;
            }
        }
    }
    let drawable = hand.has_glyph(render_ch);

    if drawable {
        let base_size = f64::from(ctx.em) * plan.scale * gs;
        let hand_w = f64::from(hand.glyph_width(render_ch, ctx.em)) / f64::from(ctx.em);
        let size = if reserved_em > 0.0 && hand_w > reserved_em * 1.08 {
            base_size * (reserved_em / hand_w).max(0.6)
        } else {
            base_size
        };
        let reserved_px = reserved_em * s * gs;
        let hand_px = f64::from(hand.glyph_width(render_ch, size as f32));
        let dx = px + (reserved_px - hand_px) / 2.0;
        hand.rasterize_styled(
            render_ch,
            size as f32,
            dx as f32,
            py as f32,
            mask,
            width,
            height,
            ctx.steady,
        );
        return;
    }

    // T3：内置 KaTeX 字体兜底
    if let Some(face) = ctx.fonts.face(font) {
        let size = (f64::from(ctx.em) * plan.scale * gs) as f32;
        face.rasterize(ch, size, px as f32, py as f32, mask, width, height);
    }
}

/// 半角等价替换（§2.2）。
fn equivalence(ch: char) -> Option<char> {
    match ch {
        '−' => Some('-'),
        '∗' => Some('*'),
        '′' => Some('\''),
        '∘' => Some('°'),
        _ => None,
    }
}

fn paint(
    strokes: &[PenStroke],
    thickness: f32,
    ctx: &DrawCtx<'_>,
    seed: u64,
    mask: &mut [bool],
    width: usize,
    height: usize,
) {
    let style = StrokeStyle {
        thickness,
        jitter: if ctx.steady { 0.0 } else { STRUCT_JITTER },
        seed,
    };
    let Some((bx, by, bw, bh, cov)) = shapes::stroke_coverage(strokes, &style, width, height) else {
        return;
    };
    for row in 0..bh {
        let ty = by + row;
        if ty >= height {
            break;
        }
        for col in 0..bw {
            if cov[row * bw + col] < STROKE_THRESHOLD {
                continue;
            }
            let tx = bx + col;
            if tx < width {
                mask[ty * width + tx] = true;
            }
        }
    }
}

/// 结构件（定界符 / ∑ ∫ / 根号）的笔画。坐标为页面像素，`base` 是基线。
fn delimiter_strokes(
    ch: char,
    left: f64,
    base: f64,
    w: f64,
    h: f64,
    d: f64,
    em: f64,
) -> Option<Vec<PenStroke>> {
    let (l, b, w, h, d) = (left as f32, base as f32, w as f32, h.max(1.0) as f32, d.max(0.0) as f32);
    let stroke = |x1: f64, y1: f64, x2: f64, y2: f64| PenStroke::Line {
        x1: x1 as f32,
        y1: y1 as f32,
        x2: x2 as f32,
        y2: y2 as f32,
    };
    let _ = em;
    let out = match ch {
        '(' => vec![PenStroke::Cubic {
            p0: [l + w * 0.88, b - h],
            c1: [l + w * 0.02, b - h * 0.72],
            c2: [l + w * 0.02, b + d * 0.72],
            p1: [l + w * 0.88, b + d],
        }],
        ')' => vec![PenStroke::Cubic {
            p0: [l + w * 0.12, b - h],
            c1: [l + w * 0.98, b - h * 0.72],
            c2: [l + w * 0.98, b + d * 0.72],
            p1: [l + w * 0.12, b + d],
        }],
        '[' => vec![PenStroke::Polyline {
            pts: vec![
                [l + w * 0.85, b - h],
                [l + w * 0.15, b - h],
                [l + w * 0.15, b + d],
                [l + w * 0.85, b + d],
            ],
        }],
        ']' => vec![PenStroke::Polyline {
            pts: vec![
                [l + w * 0.15, b - h],
                [l + w * 0.85, b - h],
                [l + w * 0.85, b + d],
                [l + w * 0.15, b + d],
            ],
        }],
        '{' => vec![PenStroke::Brace {
            x: l,
            y: b - h,
            w,
            h: h + d,
            side: BraceSide::Left,
        }],
        '}' => vec![PenStroke::Brace {
            x: l,
            y: b - h,
            w,
            h: h + d,
            side: BraceSide::Right,
        }],
        '|' => vec![stroke(f64::from(l + w * 0.5), f64::from(b - h), f64::from(l + w * 0.5), f64::from(b + d))],
        '‖' => vec![
            stroke(f64::from(l + w * 0.3), f64::from(b - h), f64::from(l + w * 0.3), f64::from(b + d)),
            stroke(f64::from(l + w * 0.7), f64::from(b - h), f64::from(l + w * 0.7), f64::from(b + d)),
        ],
        '⟨' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.85, b - h], [l + w * 0.15, b], [l + w * 0.85, b + d]],
        }],
        '⟩' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.15, b - h], [l + w * 0.85, b], [l + w * 0.15, b + d]],
        }],
        '⌊' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.15, b - h], [l + w * 0.15, b + d], [l + w * 0.85, b + d]],
        }],
        '⌋' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.85, b - h], [l + w * 0.85, b + d], [l + w * 0.15, b + d]],
        }],
        '⌈' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.15, b + d], [l + w * 0.15, b - h], [l + w * 0.85, b - h]],
        }],
        '⌉' => vec![PenStroke::Polyline {
            pts: vec![[l + w * 0.85, b + d], [l + w * 0.85, b - h], [l + w * 0.15, b - h]],
        }],
        '√' => vec![PenStroke::Polyline {
            pts: vec![
                [l + w * 0.02, b - h * 0.45],
                [l + w * 0.22, b - h * 0.55],
                [l + w * 0.42, b + d],
                [l + w * 0.98, b - h * 0.95],
            ],
        }],
        '∑' => vec![PenStroke::Polyline {
            pts: vec![
                [l + w * 0.9, b - h],
                [l + w * 0.1, b - h],
                [l + w * 0.62, b],
                [l + w * 0.1, b + d],
                [l + w * 0.9, b + d],
            ],
        }],
        '∏' => vec![
            stroke(f64::from(l + w * 0.05), f64::from(b - h), f64::from(l + w * 0.95), f64::from(b - h)),
            stroke(f64::from(l + w * 0.12), f64::from(b - h), f64::from(l + w * 0.12), f64::from(b + d)),
            stroke(f64::from(l + w * 0.88), f64::from(b - h), f64::from(l + w * 0.88), f64::from(b + d)),
        ],
        '∫' => vec![PenStroke::Cubic {
            p0: [l + w * 0.9, b - h],
            c1: [l - w * 0.05, b - h * 0.75],
            c2: [l + w * 1.05, b + d * 0.75],
            p1: [l + w * 0.1, b + d],
        }],
        '∮' => vec![
            PenStroke::Cubic {
                p0: [l + w * 0.9, b - h],
                c1: [l - w * 0.05, b - h * 0.75],
                c2: [l + w * 1.05, b + d * 0.75],
                p1: [l + w * 0.1, b + d],
            },
            PenStroke::Ellipse {
                x: l + w * 0.3,
                y: b - h * 0.18,
                w: w * 0.36,
                h: (h + d) * 0.22,
            },
        ],
        '⋃' => vec![PenStroke::Cubic {
            p0: [l + w * 0.02, b - h],
            c1: [l + w * 0.02, b + d],
            c2: [l + w * 0.98, b + d],
            p1: [l + w * 0.98, b - h],
        }],
        '⋂' => vec![PenStroke::Cubic {
            p0: [l + w * 0.02, b + d],
            c1: [l + w * 0.02, b - h],
            c2: [l + w * 0.98, b - h],
            p1: [l + w * 0.98, b + d],
        }],
        _ => return None,
    };
    Some(out)
}

/// 窄重音（`\bar` `\hat` …）的笔画：位置按 em 给，不依赖 KaTeX 的度量。
fn accent_strokes(code: u32, left: f64, base: f64, advance: f32) -> Option<Vec<PenStroke>> {
    let l = left as f32;
    let b = base as f32;
    let w = advance.max(1.0);
    let dot_r = (w * 0.09).max(1.0);
    let out = match code {
        0x02C9 | 0x00AF => vec![PenStroke::Line {
            x1: l + w * 0.1,
            y1: b - w * 0.62,
            x2: l + w * 0.9,
            y2: b - w * 0.62,
        }],
        0x005E => vec![PenStroke::Polyline {
            pts: vec![
                [l + w * 0.08, b - w * 0.5],
                [l + w * 0.5, b - w * 0.78],
                [l + w * 0.92, b - w * 0.5],
            ],
        }],
        0x007E | 0x02DC => vec![PenStroke::Squiggle {
            x: l + w * 0.05,
            y: b - w * 0.82,
            w: w * 0.9,
            h: w * 0.16,
            hat: false,
        }],
        0x02D9 => vec![PenStroke::Dot {
            x: l + w * 0.5,
            y: b - w * 0.66,
            r: dot_r,
        }],
        0x00A8 => vec![
            PenStroke::Dot { x: l + w * 0.32, y: b - w * 0.66, r: dot_r },
            PenStroke::Dot { x: l + w * 0.68, y: b - w * 0.66, r: dot_r },
        ],
        0x20D7 => vec![PenStroke::Arrow {
            x1: l + w * 0.08,
            y1: b - w * 0.6,
            x2: l + w * 0.92,
            y2: b - w * 0.6,
            both: false,
        }],
        0x20DB => vec![
            PenStroke::Dot { x: l + w * 0.25, y: b - w * 0.66, r: dot_r },
            PenStroke::Dot { x: l + w * 0.5, y: b - w * 0.66, r: dot_r },
            PenStroke::Dot { x: l + w * 0.75, y: b - w * 0.66, r: dot_r },
        ],
        _ => return None,
    };
    Some(out)
}

/// 把 RaTeX 的 SVG 风格路径拍平成折线（页面像素）。
fn flatten_path(commands: &[PathCommand], ox: f64, oy: f64, s: f64) -> Vec<[f32; 2]> {
    let tx = |x: f64| (ox + x * s) as f32;
    let ty = |y: f64| (oy + y * s) as f32;
    let mut pts: Vec<[f32; 2]> = Vec::new();
    let mut cur = [0.0f64, 0.0f64];
    for cmd in commands {
        match *cmd {
            PathCommand::MoveTo { x, y } => {
                cur = [x, y];
                pts.push([tx(x), ty(y)]);
            }
            PathCommand::LineTo { x, y } => {
                cur = [x, y];
                pts.push([tx(x), ty(y)]);
            }
            PathCommand::QuadTo { x1, y1, x, y } => {
                let p0 = cur;
                for i in 1..=6 {
                    let t = f64::from(i) / 6.0;
                    let mt = 1.0 - t;
                    let px = mt * mt * p0[0] + 2.0 * mt * t * x1 + t * t * x;
                    let py = mt * mt * p0[1] + 2.0 * mt * t * y1 + t * t * y;
                    pts.push([tx(px), ty(py)]);
                }
                cur = [x, y];
            }
            PathCommand::CubicTo { x1, y1, x2, y2, x, y } => {
                let p0 = cur;
                for i in 1..=8 {
                    let t = f64::from(i) / 8.0;
                    let mt = 1.0 - t;
                    let w0 = mt * mt * mt;
                    let w1 = 3.0 * mt * mt * t;
                    let w2 = 3.0 * mt * t * t;
                    let w3 = t * t * t;
                    let px = w0 * p0[0] + w1 * x1 + w2 * x2 + w3 * x;
                    let py = w0 * p0[1] + w1 * y1 + w2 * y2 + w3 * y;
                    pts.push([tx(px), ty(py)]);
                }
                cur = [x, y];
            }
            PathCommand::Close => {}
        }
    }
    pts
}

/// 填充路径（箭头 / 帽子 / 大括号）分类与手绘（附录 C.2）。
fn draw_math_path(
    pts: &[[f32; 2]],
    fill: bool,
    ctx: &DrawCtx<'_>,
    seed: u64,
    mask: &mut [bool],
    width: usize,
    height: usize,
) {
    let th = (f64::from(ctx.em) * f64::from(STROKE_EM) * 1.2).max(f64::from(STROKE_MIN_PX)) as f32;
    if !fill {
        paint(&[PenStroke::Polyline { pts: pts.to_vec() }], th, ctx, seed, mask, width, height);
        return;
    }
    let (min_x, max_x, min_y, max_y) = bbox(pts);
    let (w, h) = (max_x - min_x, max_y - min_y);
    if w <= 0.5 || h <= 0.5 {
        return;
    }
    match classify_path(pts) {
        PathKind::Arrow { head_left, both } => {
            let y = min_y + h * 0.5;
            let (x1, x2) = if head_left { (max_x, min_x) } else { (min_x, max_x) };
            paint(
                &[PenStroke::Arrow { x1, y1: y, x2, y2: y, both }],
                th,
                ctx,
                seed,
                mask,
                width,
                height,
            );
        }
        PathKind::Hat => paint(
            &[PenStroke::Polyline {
                pts: vec![[min_x, max_y], [min_x + w * 0.5, min_y], [max_x, max_y]],
            }],
            th,
            ctx,
            seed,
            mask,
            width,
            height,
        ),
        PathKind::Wave => paint(
            &[PenStroke::Squiggle {
                x: min_x,
                y: min_y,
                w,
                h,
                hat: false,
            }],
            th,
            ctx,
            seed,
            mask,
            width,
            height,
        ),
        PathKind::Brace => {
            // 大括号：两端在基线侧、中点出尖。尖朝上（overbrace）还是朝下（underbrace）
            // 看中点与两端的平均高度，不能用画布绝对坐标判。
            let mid = (min_x + max_x) * 0.5;
            let mean = |v: Vec<f32>| {
                if v.is_empty() {
                    0.0
                } else {
                    v.iter().sum::<f32>() / v.len() as f32
                }
            };
            let mid_y = mean(
                pts.iter()
                    .filter(|p| (p[0] - mid).abs() < w * 0.12)
                    .map(|p| p[1])
                    .collect(),
            );
            let end_y = mean(
                pts.iter()
                    .filter(|p| p[0] <= min_x + w * 0.08 || p[0] >= max_x - w * 0.08)
                    .map(|p| p[1])
                    .collect(),
            );
            let (tip_y, base_y) = if mid_y <= end_y {
                (min_y, max_y)
            } else {
                (max_y, min_y)
            };
            let strokes = vec![
                PenStroke::Cubic {
                    p0: [min_x, base_y],
                    c1: [min_x + w * 0.30, base_y],
                    c2: [mid - w * 0.22, tip_y],
                    p1: [mid, tip_y],
                },
                PenStroke::Cubic {
                    p0: [mid, tip_y],
                    c1: [mid + w * 0.22, tip_y],
                    c2: [max_x - w * 0.30, base_y],
                    p1: [max_x, base_y],
                },
            ];
            paint(&strokes, th, ctx, seed, mask, width, height);
        }
        PathKind::Unknown => fill_polygon(pts, mask, width, height),
    }
}

enum PathKind {
    Arrow { head_left: bool, both: bool },
    Hat,
    Wave,
    Brace,
    Unknown,
}

fn bbox(pts: &[[f32; 2]]) -> (f32, f32, f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in pts {
        min_x = min_x.min(p[0]);
        max_x = max_x.max(p[0]);
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    }
    (min_x, max_x, min_y, max_y)
}

/// 按"沿 x 分 5 段量上下轮廓"分类（附录 C.2）。
fn classify_path(pts: &[[f32; 2]]) -> PathKind {
    let (min_x, max_x, min_y, max_y) = bbox(pts);
    let (w, hgt) = (max_x - min_x, max_y - min_y);
    if w <= 0.0 || hgt <= 0.0 {
        return PathKind::Unknown;
    }
    const N: usize = 5;
    let mut top = [f32::INFINITY; N];
    let mut bot = [f32::NEG_INFINITY; N];
    let mut empty = [true; N];
    for p in pts {
        let idx = (((p[0] - min_x) / w * N as f32) as usize).min(N - 1);
        top[idx] = top[idx].min(p[1]);
        bot[idx] = bot[idx].max(p[1]);
        empty[idx] = false;
    }
    let thick: Vec<f32> = (0..N)
        .map(|i| if empty[i] { 0.0 } else { bot[i] - top[i] })
        .collect();

    // ① 两端厚度差大 → 箭头
    if (thick[4] - thick[0]).abs() >= 0.4 * hgt {
        return PathKind::Arrow {
            head_left: thick[0] > thick[4],
            both: false,
        };
    }
    // ② 两端厚、中间细
    if thick[0] >= 0.5 * hgt && thick[4] >= 0.5 * hgt && thick[1] <= 0.45 * hgt && thick[3] <= 0.45 * hgt {
        if empty[2] || thick[2] <= 0.25 * hgt {
            return PathKind::Arrow { head_left: false, both: true };
        }
        if (top[1] - top[3]).abs() > 0.25 * hgt {
            return PathKind::Wave;
        }
        return PathKind::Brace;
    }
    // ③ 左右对称：中间上沿更高 → 帽子；更低 → 波浪
    let mid_top = top[2];
    let side_top = top[0].min(top[4]);
    if mid_top.is_finite() && side_top.is_finite() {
        if side_top - mid_top > 0.2 * hgt {
            return PathKind::Hat;
        }
        if mid_top - side_top > 0.2 * hgt {
            return PathKind::Wave;
        }
    }
    PathKind::Unknown
}

/// 认不出的填充路径：按偶奇规则填充多边形（罕见路径的兜底）。
fn fill_polygon(pts: &[[f32; 2]], mask: &mut [bool], width: usize, height: usize) {
    let (min_x, max_x, min_y, max_y) = bbox(pts);
    let x0 = (min_x.floor().max(0.0)) as usize;
    let x1 = (max_x.ceil().min(width as f32 - 1.0)) as usize;
    let y0 = (min_y.floor().max(0.0)) as usize;
    let y1 = (max_y.ceil().min(height as f32 - 1.0)) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    for y in y0..=y1 {
        let py = y as f32 + 0.5;
        for x in x0..=x1 {
            let px = x as f32 + 0.5;
            let mut inside = false;
            let n = pts.len();
            let mut j = n - 1;
            for i in 0..n {
                let (xi, yi) = (pts[i][0], pts[i][1]);
                let (xj, yj) = (pts[j][0], pts[j][1]);
                if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                    inside = !inside;
                }
                j = i;
            }
            if inside {
                mask[y * width + x] = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn katex_glyph_advance_is_one_em_per_font_size() {
        let fonts = MathFonts::global();
        // 附录 A 实测值：归一化（em_px 的 upem 修正）之后才成立
        assert!((fonts.advance_em("Size2-Regular", '∑') - 1.444).abs() < 1e-2, "∑ {}", fonts.advance_em("Size2-Regular", '∑'));
        assert!((fonts.advance_em("Size4-Regular", '{') - 0.806).abs() < 1e-2);
        assert!((fonts.advance_em("Main-Regular", '√') - 0.833).abs() < 1e-2);
    }

    #[test]
    fn plan_quadratic_formula_matches_reference_size() {
        let fonts = MathFonts::global();
        let plan = plan("x = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}", true, None, fonts).unwrap();
        assert!((plan.width - 8.92).abs() < 0.35, "width {}", plan.width);
        assert!((plan.height - 1.59).abs() < 0.35, "height {}", plan.height);
        assert!((plan.depth - 0.69).abs() < 0.35, "depth {}", plan.depth);
    }

    #[test]
    fn plan_sum_and_matrix() {
        let fonts = MathFonts::global();
        let sum = plan("\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}", true, None, fonts).unwrap();
        assert!((sum.width - 7.23).abs() < 0.5, "width {}", sum.width);
        let matrix = plan("\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}", true, None, fonts).unwrap();
        assert!((matrix.width - 3.52).abs() < 0.3, "width {}", matrix.width);
    }

    #[test]
    fn stretchy_delim_is_detected_at_plan_time() {
        let fonts = MathFonts::global();
        assert!(plan("\\left(\\frac{a}{b}\\right)", true, None, fonts).unwrap().stretchy_delim);
        assert!(!plan("(a+b)", false, None, fonts).unwrap().stretchy_delim);
        assert!(plan("\\begin{cases} a & b \\\\ c & d \\end{cases}", true, None, fonts)
            .unwrap()
            .stretchy_delim);
    }

    #[test]
    fn parse_error_carries_position() {
        let fonts = MathFonts::global();
        let err = plan("\\frac{a}", false, None, fonts).unwrap_err();
        assert!(matches!(err, MathError::Parse(_, Some(_))), "{err:?}");
        assert!(friendly_error(&err).contains("花括号"));
    }

    #[test]
    fn oversized_formula_is_rejected() {
        let fonts = MathFonts::global();
        let err = plan("\\rule{10000em}{1em}", false, None, fonts).unwrap_err();
        assert!(matches!(err, MathError::TooLarge(_)), "{err:?}");
    }

    #[test]
    fn wide_formula_wraps_and_scales() {
        let fonts = MathFonts::global();
        let src = "a+b+c+d+e+f+g+h+i+j+k+l+m+n+o+p = q+r+s+t+u+v+w+x+y+z";
        let plan = plan(src, true, Some(6.0), fonts).unwrap();
        assert!(plan.rows.len() > 1);
        assert!(plan.scale <= 1.0);
        assert!(plan.width <= 6.0 + 1e-6);
    }

    #[test]
    fn wrapped_plan_dims_cover_all_rows() {
        let fonts = MathFonts::global();
        let src = "a+b+c+d+e+f+g+h+i+j+k+l+m+n+o+p = q+r+s+t+u+v+w+x+y+z";
        let plan = plan(src, true, Some(6.0), fonts).unwrap();
        assert!(plan.rows.len() > 1);
        let first = &plan.rows[0];
        let last_base = *plan.row_base.last().unwrap();
        let last = plan.rows.last().unwrap();
        // 整式高度 = 首行基线以上的部分；深度 = 末行基线 + 末行深（多行往基线下方堆）。
        // plan 里的尺寸已乘缩放系数，行数据保持未缩放。
        let s = plan.scale;
        assert!((plan.height - first.height * s).abs() < 1e-6, "height {}", plan.height);
        assert!(
            (plan.depth - (last_base + last.depth) * s).abs() < 1e-6,
            "depth {} vs {}",
            plan.depth,
            (last_base + last.depth) * s
        );
        assert!(plan.depth > plan.height, "折行后应明显往基线下方延伸");
    }

    #[test]
    fn source_mask_has_ink_and_reports_errors() {
        let Some(path) = crate::core::math_render::tests::system_font_path() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let hand = FontFace::load(&path, 32.0).unwrap();
        let (w, h, mask, notes) =
            render_source_mask("\\frac{a}{b} + \\sqrt{x}", false, &hand, 32.0, false).unwrap();
        assert!(w > 10 && h > 10, "{w}x{h}");
        assert!(mask.iter().any(|&b| b), "预览应产生墨迹");
        assert!(notes.is_empty());

        let err = render_source_mask("\\frac{a}", false, &hand, 32.0, false).unwrap_err();
        assert!(friendly_error(&err).contains("花括号"));
    }

    fn system_font_path() -> Option<std::path::PathBuf> {
        [
            r"C:\Windows\Fonts\simkai.ttf",
            r"C:\Windows\Fonts\Inkfree.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ]
        .iter()
        .map(std::path::PathBuf::from)
        .find(|p| p.is_file())
    }

    #[test]
    fn arbitrary_input_never_panics() {
        let fonts = MathFonts::global();
        for src in ["", "$", "\\", "x^", "\\left(", "\\begin{matrix}", "\\frac{{a}}{{b}}"] {
            let _ = plan(src, false, Some(10.0), fonts);
        }
    }
}
