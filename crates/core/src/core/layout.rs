//! 排版：逐字符绘制、行/字/字号高斯扰动、end_chars/start_chars 换行规则。
//!
//! 对应 Python 版 `engine_fast._layout_page` 的逻辑翻译。
//! 随机数消耗顺序保持与 Python 版一致（逐字符：行扰动 → 字号扰动 → 字距扰动），
//! 便于未来用 golden 样本做迁移验收。

use rand::Rng;
// rand 0.10 起 `random`/`random_range`/`random_bool` 等消费型方法
// 从 `Rng` 拆到扩展 trait `RngExt`，需显式引入。
use rand::RngExt;
use rand_distr::{Distribution, Normal};
use std::sync::Arc;

use crate::core::font::FontFace;
use crate::core::math_render::{self, FormulaPlan, MathFonts};
use crate::core::math_scan;
use crate::core::models::{
    Align, HandwritingParams, MathDiagnostic, MiswriteMode, Paragraph, StrikeoutStyle,
};

/// 字体解析器函数类型别名。
pub type FontResolver<'a, 'f> = dyn Fn(&str) -> Option<&'f FontFace> + 'a;

/// 单个样式层的扰动与颜色参数。
#[derive(Debug, Clone, PartialEq)]
pub struct PerturbStyle {
    pub fill: [u8; 3],
    pub printed: bool,
    pub perturb_x_sigma: f32,
    pub perturb_y_sigma: f32,
    pub perturb_theta_sigma: f32,
}

impl PerturbStyle {
    pub fn new(fill: [u8; 3], printed: bool, px: f32, py: f32, pt: f32) -> Self {
        if printed {
            Self {
                fill,
                printed: true,
                perturb_x_sigma: 0.0,
                perturb_y_sigma: 0.0,
                perturb_theta_sigma: 0.0,
            }
        } else {
            Self {
                fill,
                printed: false,
                perturb_x_sigma: px,
                perturb_y_sigma: py,
                perturb_theta_sigma: pt,
            }
        }
    }

    pub fn is_printed(&self) -> bool {
        self.printed
            || (self.perturb_x_sigma == 0.0
                && self.perturb_y_sigma == 0.0
                && self.perturb_theta_sigma == 0.0)
    }

    pub fn matches(&self, other: &PerturbStyle) -> bool {
        self.fill == other.fill
            && self.is_printed() == other.is_printed()
            && (self.perturb_x_sigma - other.perturb_x_sigma).abs() < 1e-5
            && (self.perturb_y_sigma - other.perturb_y_sigma).abs() < 1e-5
            && (self.perturb_theta_sigma - other.perturb_theta_sigma).abs() < 1e-5
    }
}

/// 单个样式层的掩码数据。
#[derive(Debug, Clone)]
pub struct StyledLayer {
    pub style: PerturbStyle,
    pub mask: Vec<bool>,
}

/// 一行排版结果，包含组合掩码与各样式分层。
#[derive(Debug, Clone)]
pub struct StyledLine {
    /// 组合掩码（所有 layer 叠加，兼容已有测试与快速空判断）。
    pub mask: Option<Vec<bool>>,
    /// 相对该行绘制基线的垂直偏移。
    pub offset: f32,
    /// 该行占用的纵向高度：正文恒为 line_spacing（公式不改变行距、允许溢出）；
    /// 文字区域里含公式的行会按公式撑高。
    pub advance: f32,
    /// 各样式分层。
    pub layers: Vec<StyledLayer>,
}

/// 公式排版上下文：字库、诊断与手绘笔画的种子来源。
///
/// `Some(..)` 才会识别 `$…$`；`None` 时整条流水线退回改造前的路径
/// （这也是 `math_enabled = false` 的落点）。
pub struct MathCtx<'a> {
    pub fonts: &'a MathFonts,
    /// 解析失败的公式（位置 + 中文原因）
    pub diag: Vec<MathDiagnostic>,
    /// 手绘笔画的种子来源
    pub seed: u64,
    /// 诊断里的区域下标（None = 正文）
    pub region: Option<usize>,
    /// 当前段落下标（诊断定位用；`layout_paragraphs_with_math` 逐段更新）
    pub para: usize,
}

/// 公式在 `ResolvedChar` 里的占位字符（U+FFFC OBJECT REPLACEMENT CHARACTER）。
const MATH_PLACEHOLDER: char = '\u{FFFC}';

/// 一页排版结果，包含该页所有样式分层。
#[derive(Debug, Clone)]
pub struct StyledPage {
    pub layers: Vec<StyledLayer>,
}

impl StyledPage {
    /// 合并所有图层为单一布尔掩码（用于测试或单一背景渲染）。
    pub fn to_combined_mask(&self, width: usize, height: usize) -> Vec<bool> {
        let mut mask = vec![false; width * height];
        for layer in &self.layers {
            for (idx, &b) in layer.mask.iter().enumerate() {
                if b && idx < mask.len() {
                    mask[idx] = true;
                }
            }
        }
        mask
    }
}

/// 一页排版结果。
pub struct LayoutResult {
    /// `width * height` 的前景掩码（逐行）。
    pub mask: Vec<bool>,
    /// 本页消费的字符数（含换行符）。
    pub consumed: usize,
}


/// 在掩码中画一条带厚度的线段（删除线 / 符号图形基元）。逐行 bool 掩码，越界自动忽略。
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_thick_line(
    mask: &mut [bool],
    width: usize,
    height: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
) {
    let r = thickness / 2.0;
    let steps = ((x1 - x0).abs().max((y1 - y0).abs())).ceil().max(1.0) as usize;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let cx = x0 + (x1 - x0) * t;
        let cy = y0 + (y1 - y0) * t;
        let x_lo = (cx - r).floor() as isize;
        let x_hi = (cx + r).ceil() as isize;
        let y_lo = (cy - r).floor() as isize;
        let y_hi = (cy + r).ceil() as isize;
        for yy in y_lo..=y_hi {
            for xx in x_lo..=x_hi {
                if xx >= 0 && yy >= 0 && (xx as usize) < width && (yy as usize) < height {
                    mask[(yy as usize) * width + (xx as usize)] = true;
                }
            }
        }
    }
}

const COMMON_CHINESE_CHARS: &[char] = &[
    '的', '一', '是', '在', '了', '不', '和', '有', '大', '这', '主', '中', '人', '国', '为', '以', '我', '分', '们', '行',
    '产', '作', '本', '经', '发', '社', '工', '己', '等', '均', '部', '样', '出', '门', '家', '理', '学', '对', '里', '后',
    '小', '多', '下', '心', '然', '事', '资', '力', '么', '得', '之', '都', '平', '因', '起', '只', '没', '生', '量', '建',
    '长', '现', '前', '性', '那', '系', '各', '进', '最', '及', '外', '治', '与', '公', '向', '情', '老', '正', '路', '解',
    '问', '反', '政', '化', '无', '其', '期', '高', '强', '使', '教', '定', '重', '社', '特', '立', '体', '政', '代', '通',
    '度', '意', '见', '指', '表', '命', '战', '民', '保', '机', '关', '各', '党', '建', '议', '写', '论', '设', '合', '名',
    '同', '由', '接', '收', '改', '新', '想', '打', '放', '儿', '加', '用', '及', '那', '此', '实', '决', '求', '美', '品',
    '书', '样', '要', '治', '法', '务', '制', '度', '清', '楚', '确', '认', '真', '实', '各', '部', '委', '局', '厅', '所'
];

pub(crate) fn get_wrong_char(ch: char, rng: &mut impl Rng) -> char {
    if ch.is_ascii_uppercase() {
        let mut wrong_ch = ch;
        while wrong_ch == ch {
            wrong_ch = (b'A' + rng.random_range(0..26)) as char;
        }
        wrong_ch
    } else if ch.is_ascii_lowercase() {
        let mut wrong_ch = ch;
        while wrong_ch == ch {
            wrong_ch = (b'a' + rng.random_range(0..26)) as char;
        }
        wrong_ch
    } else if ch.is_ascii_digit() {
        let mut wrong_ch = ch;
        while wrong_ch == ch {
            wrong_ch = (b'0' + rng.random_range(0..10)) as char;
        }
        wrong_ch
    } else if ('\u{4e00}'..='\u{9fa5}').contains(&ch) {
        let mut wrong_ch = ch;
        while wrong_ch == ch {
            let idx = rng.random_range(0..COMMON_CHINESE_CHARS.len());
            wrong_ch = COMMON_CHINESE_CHARS[idx];
        }
        wrong_ch
    } else {
        ch
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_bezier_line(
    mask: &mut [bool],
    width: usize,
    height: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    waviness: f32,
    rng: &mut impl Rng,
) {
    let mx = (x0 + x1) / 2.0;
    let my = (y0 + y1) / 2.0;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let nx = -dy / len;
    let ny = dx / len;

    let offset = if waviness <= 0.0 { 0.0 } else { rng.random_range(-waviness..=waviness) };
    let cx = mx + nx * offset;
    let cy = my + ny * offset;

    let mut prev_x = x0;
    let mut prev_y = y0;
    for step in 1..=5 {
        let t = step as f32 / 5.0;
        let mt = 1.0 - t;
        let curr_x = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1;
        let curr_y = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y1;
        draw_thick_line(mask, width, height, prev_x, prev_y, curr_x, curr_y, thickness);
        prev_x = curr_x;
        prev_y = curr_y;
    }
}

/// 对错字字符绘制删除线（与可选的上方小字重写）。
/// `y_top` 为该字符的行顶坐标（同 layout_page/placed 的 y 语义），`angle` 为删除线倾角（rad）；
/// `draw_small` 为 true 时在正上方略偏右补画小一号重写（Above 模式）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_miswrite(
    mask: &mut [bool],
    width: usize,
    height: usize,
    font: &FontFace,
    wrong_ch: char,
    correct_ch: char,
    x: f32,
    y_top: f32,
    size: f32,
    angle: f32,
    draw_small: bool,
    style: StrikeoutStyle,
    rng: &mut impl Rng,
) {
    use rand::SeedableRng;
    let seed = rng.random::<u64>();
    let mut local_rng = rand::rngs::StdRng::seed_from_u64(seed);
    let rng = &mut local_rng;

    let wrong_advance = font.glyph_width(wrong_ch, size);
    let mid_x = x + wrong_advance / 2.0; // Centered on typo character
    let mid_y = y_top + font.ascent(size) * 0.45;
    
    let (ct, st) = (angle.cos(), angle.sin());
    let half_w = wrong_advance * 0.55;
    let half_h = size * 0.4;
    let thickness = (size * 0.035).max(1.5);
    let waviness = size * 0.08;

    match style {
        StrikeoutStyle::Line => {
            let rx = half_w * ct;
            let ry = half_w * st;
            draw_bezier_line(mask, width, height, mid_x - rx, mid_y - ry, mid_x + rx, mid_y + ry, thickness, waviness, rng);
        }
        StrikeoutStyle::DoubleLine => {
            let rx = half_w * ct;
            let ry = half_w * st;
            
            // Draw top parallel line
            let offset_y = size * 0.1;
            draw_bezier_line(mask, width, height, mid_x - rx, mid_y - ry - offset_y, mid_x + rx, mid_y + ry - offset_y, thickness, waviness, rng);
            // Draw bottom parallel line
            draw_bezier_line(mask, width, height, mid_x - rx, mid_y - ry + offset_y, mid_x + rx, mid_y + ry + offset_y, thickness, waviness, rng);
        }
        StrikeoutStyle::Slash => {
            // Draw single diagonal slash
            let x0 = mid_x + half_w * 0.7;
            let y0 = mid_y - half_h;
            let x1 = mid_x - half_w * 0.7;
            let y1 = mid_y + half_h;
            draw_bezier_line(mask, width, height, x0, y0, x1, y1, thickness, waviness, rng);
        }
        StrikeoutStyle::Cross => {
            // Diagonal line 1
            let x0_1 = mid_x - half_w * 0.7;
            let y0_1 = mid_y - half_h;
            let x1_1 = mid_x + half_w * 0.7;
            let y1_1 = mid_y + half_h;
            draw_bezier_line(mask, width, height, x0_1, y0_1, x1_1, y1_1, thickness, waviness, rng);
            
            // Diagonal line 2
            let x0_2 = mid_x + half_w * 0.7;
            let y0_2 = mid_y - half_h;
            let x1_2 = mid_x - half_w * 0.7;
            let y1_2 = mid_y + half_h;
            draw_bezier_line(mask, width, height, x0_2, y0_2, x1_2, y1_2, thickness, waviness, rng);
        }
    }

    if draw_small {
        // Rewrite height adjusted closer to y_top with slight random perturbation
        let small = (size * 0.6).max(1.0);
        let rx_offset = rng.random_range(-size * 0.03..=size * 0.03);
        let ry_offset = rng.random_range(-size * 0.03..=size * 0.03);
        let small_x = x + wrong_advance * 0.45 + rx_offset;
        let small_baseline = (y_top - size * 0.45 + font.ascent(small) + ry_offset).max(font.ascent(small));
        font.rasterize(correct_ch, small, small_x, small_baseline, mask, width, height);
    }
}

/// 排版一页文字，返回前景掩码与本页消费的字符数。
///
/// 坐标约定：`y` 为行**顶部**坐标（与 Python 版 `_layout_page` 一致），
/// 光栅化时通过 `ascent` 换算为基线坐标。
pub fn layout_page(
    params: &HandwritingParams,
    font: &FontFace,
    rng: &mut impl Rng,
    text: &str,
    start: usize,
    width: usize,
    height: usize,
) -> LayoutResult {
    layout_text(params, font, rng, text, start, width, height, false)
}

/// 泛化排版：在任意 `width × height` 画布内排版文字（对应 Python 版
/// `_layout_text`）。页面路径传背景尺寸；区域路径传框选矩形宽高并置
/// `force_first_line = true`——矩形再矮也至少排一行，否则矮区域一个字都画不出。
#[allow(clippy::too_many_arguments)]
pub fn layout_text(
    params: &HandwritingParams,
    font: &FontFace,
    rng: &mut impl Rng,
    text: &str,
    start: usize,
    width: usize,
    height: usize,
    force_first_line: bool,
) -> LayoutResult {
    let width_f = width as f32;
    let mut mask = vec![false; width * height];

    let chars: Vec<char> = text.chars().collect();
    if start >= chars.len() {
        // 纯背景预览（无文字）时不加载字体也合法：这里 font 由调用方提供，
        // 直接返回空掩码即可
        return LayoutResult { mask, consumed: start };
    }
    let text_len = chars.len();
    let line_spacing = params.total_line_spacing();
    let end_chars = params.end_chars.as_str();
    let start_chars = params.start_chars.as_str();

    let normal_line = Normal::new(0.0, f64::from(params.line_spacing_sigma)).unwrap();
    let normal_word = Normal::new(0.0, f64::from(params.word_spacing_sigma)).unwrap();
    let normal_font = Normal::new(0.0, f64::from(params.font_size_sigma)).unwrap();
    let normal_strike = Normal::new(0.0, 0.15).unwrap();

    let mut i = start;
    let mut y = if force_first_line {
        if height as f32 > params.font_size * 1.8 || params.top_margin > 0.0 {
            params.top_margin
        } else {
            ((height as f32 - params.font_size) / 2.0).max(0.0)
        }
    } else {
        params.first_line_y()
    };
    let mut first_line = true;

    while y <= height as f32 - params.bottom_margin - params.font_size
        || (force_first_line && first_line)
    {
        first_line = false;
        let mut x = params.left_margin;
        let line_start_i = i;
        loop {
            if i >= text_len {
                return LayoutResult { mask, consumed: i };
            }
            let ch = chars[i];
            if ch == '\n' {
                i += 1;
                break;
            }
            // 换行规则：末尾禁止字符 / 行首禁止字符（与 Python 版一致）
            // 保护：必须至少放置了一个字符后，才允许根据边距或禁止字符换行，避免行首直接 break 导致死循环
            if i > line_start_i {
                if x > width_f - params.right_margin - 2.0 * params.font_size
                    && start_chars.contains(ch)
                {
                    break;
                }
                if x > width_f - params.right_margin - params.font_size && !end_chars.contains(ch) {
                    break;
                }
            }

            // 行纵向扰动（每字符独立，与 Python 版 rand.gauss 顺序一致）
            let yj = y + normal_line.sample(rng) as f32;

            // 字号扰动
            let mut size = params.font_size;
            if params.font_size_sigma > 0.0 {
                size = (params.font_size + normal_font.sample(rng) as f32).round().max(0.0);
            }
            let size = size.max(1.0);

            let word_noise = normal_word.sample(rng) as f32;

            // 写错字模拟：判定只影响渲染，不参与换行；rate=0 时不消耗 RNG（零回归）
            let mut is_miswrite = false;
            let mut wrong_ch = ch;
            let mut angle = 0.0;
            if params.miswrite_rate > 0.0 && rng.random_bool(f64::from(params.miswrite_rate)) {
                is_miswrite = true;
                wrong_ch = get_wrong_char(ch, rng);
                angle = normal_strike.sample(rng) as f32;
            }

            let offset = font.glyph_width(wrong_ch, size);
            let baseline_y = yj + font.ascent(size);
            font.rasterize(wrong_ch, size, x.round(), baseline_y, &mut mask, width, height);

            let char_x = x;
            x += params.word_spacing + offset + word_noise;

            i += 1;

            if is_miswrite {
                match params.miswrite_rewrite_mode {
                    MiswriteMode::Above => {
                        draw_miswrite(&mut mask, width, height, font, wrong_ch, ch, char_x, yj, size, angle, true, params.miswrite_strikeout_style, rng);
                    }
                    MiswriteMode::Rewrite => {
                        draw_miswrite(&mut mask, width, height, font, wrong_ch, ch, char_x, yj, size, angle, false, params.miswrite_strikeout_style, rng);
                        font.rasterize(ch, size, x.round(), baseline_y, &mut mask, width, height);
                        x += font.glyph_width(ch, size) + params.word_spacing;
                    }
                }
            }

            if i >= text_len {
                return LayoutResult { mask, consumed: i };
            }
        }
        if i == line_start_i && i < text_len {
            i += 1;
        }
        y += line_spacing;
    }
    LayoutResult { mask, consumed: i }
}

/// 行带分组：把行聚合 bool 数组按连续段分组，返回 [start, end) 列表。
fn split_text_rows(rows: &[bool]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, &v) in rows.iter().enumerate() {
        if v && start.is_none() {
            start = Some(idx);
        } else if !v && start.is_some() {
            groups.push((start.unwrap(), idx));
            start = None;
        }
    }
    if let Some(s) = start {
        groups.push((s, rows.len()));
    }
    groups
}

/// 渲染单个段落（分层样式支持），返回逐行 `StyledLine`。
///
/// 旧签名：不识别公式（`$` 是普通字符），行为与改造前完全一致。
pub fn layout_paragraph_styled<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    rng: &mut impl Rng,
    paragraph: &Paragraph,
    width: usize,
) -> Vec<StyledLine> {
    layout_paragraph_styled_with_math(
        params,
        default_font,
        font_resolver,
        rng,
        paragraph,
        width,
        None,
    )
}

/// 段落解析后的单个字符：字体、角色样式与排版扰动参数都已按 run / role 解析。
///
/// 普通流式段落排版与格子段落排版共用这份解析逻辑，保证两条路径对
/// 角色、打印体、颜色、字号覆盖的解释一致。
pub(crate) struct ResolvedChar<'a> {
    pub(crate) ch: char,
    pub(crate) font: &'a FontFace,
    pub(crate) font_size: f32,
    pub(crate) style: PerturbStyle,
    pub(crate) word_spacing: f32,
    pub(crate) word_spacing_sigma: f32,
    pub(crate) line_spacing_sigma: f32,
    pub(crate) font_size_sigma: f32,
    pub(crate) miswrite_rate: f32,
    pub(crate) miswrite_strikeout_style: StrikeoutStyle,
    /// 公式：`Some` 时这一项是不可拆的行内盒子（`ch` 为占位符）
    pub(crate) math: Option<Arc<FormulaPlan>>,
}

/// 把段落的 runs 解析成逐字符的绘制信息（角色字体/字号/颜色/打印体/错字设置）。
///
/// `math = Some(..)` 时把 `$…$` / `$$…$$` 压成不可拆的行内盒子；`None` 时逐字符
/// 走原路径（`$` 是普通字符）。不做任何排版/测宽，只做样式解析。
pub(crate) fn resolve_paragraph_chars<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    paragraph: &Paragraph,
    mut math: Option<&mut MathCtx<'_>>,
) -> Vec<ResolvedChar<'f>> {
    let effective_runs = paragraph.effective_runs();
    let mut resolved_chars: Vec<ResolvedChar<'f>> = Vec::new();

    for run in &effective_runs {
        let style = &run.style;
        let role = params.roles.iter().find(|r| r.id == style.role_id);

        let is_printed = style.printed || role.is_some_and(|r| r.printed) || style.role_id == 1;
        let font_size = style
            .font_size
            .or_else(|| role.and_then(|r| r.font_size))
            .unwrap_or(params.font_size);
        let font_path = style
            .font_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .or_else(|| role.map(|r| r.font_path.as_str()).filter(|p| !p.is_empty()))
            .unwrap_or(&params.font_path);
        let font = if let Some(resolver) = font_resolver {
            resolver(font_path).unwrap_or(default_font)
        } else {
            default_font
        };
        let fill = style
            .fill
            .or_else(|| role.and_then(|r| r.fill))
            .unwrap_or(params.fill);
        let word_spacing = role
            .and_then(|r| r.word_spacing)
            .unwrap_or(params.word_spacing);

        let (
            word_spacing_sigma,
            line_spacing_sigma,
            font_size_sigma,
            perturb_x_sigma,
            perturb_y_sigma,
            perturb_theta_sigma,
            miswrite_rate,
            miswrite_strikeout_style,
        ) = if is_printed {
            (
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                role.and_then(|r| r.miswrite_strikeout_style)
                    .unwrap_or(params.miswrite_strikeout_style),
            )
        } else {
            (
                role.and_then(|r| r.word_spacing_sigma)
                    .unwrap_or(params.word_spacing_sigma),
                role.and_then(|r| r.line_spacing_sigma)
                    .unwrap_or(params.line_spacing_sigma),
                role.and_then(|r| r.font_size_sigma)
                    .unwrap_or(params.font_size_sigma),
                role.and_then(|r| r.perturb_x_sigma)
                    .unwrap_or(params.perturb_x_sigma),
                role.and_then(|r| r.perturb_y_sigma)
                    .unwrap_or(params.perturb_y_sigma),
                role.and_then(|r| r.perturb_theta_sigma)
                    .unwrap_or(params.perturb_theta_sigma),
                role.and_then(|r| r.miswrite_rate)
                    .unwrap_or(params.miswrite_rate),
                role.and_then(|r| r.miswrite_strikeout_style)
                    .unwrap_or(params.miswrite_strikeout_style),
            )
        };

        let perturb_style = PerturbStyle::new(
            fill,
            is_printed,
            perturb_x_sigma,
            perturb_y_sigma,
            perturb_theta_sigma,
        );

        let mut push_char = |ch: char, math_plan: Option<Arc<FormulaPlan>>| {
            resolved_chars.push(ResolvedChar {
                ch,
                font,
                font_size,
                style: perturb_style.clone(),
                word_spacing,
                word_spacing_sigma,
                line_spacing_sigma,
                font_size_sigma,
                miswrite_rate,
                miswrite_strikeout_style,
                math: math_plan,
            });
        };

        // 公式：按 §2.1 把 run 文字切成 文字 | 公式，公式压成一个不可拆项。
        // 解析失败 → 记一条诊断，并把 `$…$` 源码原样按普通文字排。
        // 开关打开时一律走扫描器（`\$` 才会还原成普通 `$`）。
        if math.is_some() && !style.no_math {
            for seg in math_scan::scan(&run.text) {
                match seg {
                    math_scan::Segment::Text(text) => {
                        for ch in text.chars() {
                            push_char(ch, None);
                        }
                    }
                    math_scan::Segment::Math { src, display, start } => {
                        let ctx = math.as_deref_mut().unwrap();
                        match math_render::plan(src, display, None, ctx.fonts) {
                            Ok(plan) => push_char(MATH_PLACEHOLDER, Some(Arc::new(plan))),
                            Err(err) => {
                                let delim = if display { "$$" } else { "$" };
                                let mut echo: String = delim.to_string();
                                echo.push_str(src);
                                echo.push_str(delim);
                                let truncated: String = src.chars().take(80).collect();
                                ctx.diag.push(MathDiagnostic {
                                    region: ctx.region,
                                    para: ctx.para,
                                    col: start,
                                    src: truncated,
                                    message: math_render::friendly_error(&err),
                                });
                                for ch in echo.chars() {
                                    push_char(ch, None);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            for ch in run.text.chars() {
                push_char(ch, None);
            }
        }
    }

    resolved_chars
}

/// 渲染单个段落（分层样式 + 公式支持）。
///
/// `math = Some(..)` 时把 `$…$` / `$$…$$` 压成不可拆的行内盒子；
/// `None` 时逐字符走原路径（`$` 是普通字符）。
#[allow(clippy::too_many_arguments)]
pub fn layout_paragraph_styled_with_math<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    rng: &mut impl Rng,
    paragraph: &Paragraph,
    width: usize,
    math: Option<&mut MathCtx<'_>>,
) -> Vec<StyledLine> {

    let width_f = width as f32;
    let mut math = math;
    // 文字区域是自由盒子（有自动撑高），保持"公式撑高行距"的旧行为；
    // 正文要贴合信纸横线，行内公式不改变行距（见下方行高补偿与缩放）。
    let in_region = math.as_deref().is_some_and(|c| c.region.is_some());
    let line_spacing = params.total_line_spacing();
    let end_chars = params.end_chars.as_str();
    let start_chars = params.start_chars.as_str();

    let resolved_chars = resolve_paragraph_chars(
        params,
        default_font,
        font_resolver,
        paragraph,
        math.as_deref_mut(),
    );

    if resolved_chars.is_empty() || width == 0 {
        return Vec::new();
    }

    let text_len = resolved_chars.len();
    let normal_strike = Normal::new(0.0, 0.15).unwrap();

    struct Placed<'a> {
        ch: char,
        correct_ch: char,
        font: &'a FontFace,
        x: f32,
        y: f32,
        size: f32,
        line: usize,
        miswrite: bool,
        angle: f32,
        rewrite_x: f32,
        style: PerturbStyle,
        strikeout_style: StrikeoutStyle,
        math: Option<Arc<FormulaPlan>>,
    }

    let mut placed: Vec<Placed> = Vec::new();
    let mut line_x_ends: Vec<f32> = Vec::new();
    let mut line_ys: Vec<f32> = Vec::new();
    let mut i = 0;
    let mut y = line_spacing - params.font_size;

    while i < text_len {
        line_ys.push(y);
        let mut x = params.left_margin + (if i == 0 { paragraph.first_line_indent } else { 0.0 });
        let line_start_i = i;
        while i < text_len {
            let sc = &resolved_chars[i];
            let ch = sc.ch;
            if ch == '\n' {
                i += 1;
                break;
            }

            // 公式 = 不可拆的行内盒子：
            // - 行内已有内容且放不下 → 换行（公式项不消费，下一轮重新处理）；
            // - 到了行首还放不下 → 折行 + 缩小后重新规划；
            // - 不抽随机数：公式内部不做字号抖动、不参与写错字模拟。
            if let Some(plan) = &sc.math {
                let em = sc.font_size.max(1.0);
                let limit = width_f - params.right_margin;
                let natural = plan.width as f32 * em;
                if i > line_start_i && x + natural > limit {
                    break;
                }
                let mut chosen = plan.clone();
                let mut plan_w = natural;
                if x + natural > limit {
                    let avail_em = f64::from((limit - x).max(1.0)) / f64::from(em);
                    if let Some(ctx) = math.as_deref() {
                        if let Ok(re) =
                            math_render::plan(&plan.src, plan.display, Some(avail_em), ctx.fonts)
                        {
                            plan_w = re.width as f32 * em;
                            chosen = Arc::new(re);
                        }
                    }
                }
                // 行内公式保持原尺寸：正文不撑高行距，公式允许溢出到行间空白。
                placed.push(Placed {
                    ch: MATH_PLACEHOLDER,
                    correct_ch: MATH_PLACEHOLDER,
                    font: sc.font,
                    x,
                    y,
                    size: em,
                    line: line_ys.len() - 1,
                    miswrite: false,
                    angle: 0.0,
                    rewrite_x: 0.0,
                    style: sc.style.clone(),
                    strikeout_style: sc.miswrite_strikeout_style,
                    math: Some(chosen),
                });
                x += plan_w + sc.word_spacing;
                i += 1;
                continue;
            }
            // 换行规则：当前行必须至少放置了 1 个字符后，才允许根据边距或禁止字符换行，避免行首直接 break 导致死循环
            if i > line_start_i {
                if x > width_f - params.right_margin - 2.0 * sc.font_size && start_chars.contains(ch) {
                    break;
                }
                if x > width_f - params.right_margin - sc.font_size && !end_chars.contains(ch) {
                    break;
                }
            }

            let yj = if sc.line_spacing_sigma > 0.0 {
                let dist = Normal::new(0.0, f64::from(sc.line_spacing_sigma)).unwrap();
                y + dist.sample(rng) as f32
            } else {
                y
            };

            let mut size = sc.font_size;
            if sc.font_size_sigma > 0.0 {
                let dist = Normal::new(0.0, f64::from(sc.font_size_sigma)).unwrap();
                size = (sc.font_size + dist.sample(rng) as f32).round().max(0.0);
            }
            let size = size.max(1.0);

            let word_noise = if sc.word_spacing_sigma > 0.0 {
                let dist = Normal::new(0.0, f64::from(sc.word_spacing_sigma)).unwrap();
                dist.sample(rng) as f32
            } else {
                0.0
            };

            let mut is_miswrite = false;
            let mut wrong_ch = ch;
            let mut angle = 0.0;
            if sc.miswrite_rate > 0.0 && rng.random_bool(f64::from(sc.miswrite_rate)) {
                is_miswrite = true;
                wrong_ch = get_wrong_char(ch, rng);
                angle = normal_strike.sample(rng) as f32;
            }

            let offset = sc.font.glyph_width(wrong_ch, size);
            let mut rewrite_x = 0.0;
            let x_next = x + sc.word_spacing + offset + word_noise;

            if is_miswrite && params.miswrite_rewrite_mode == MiswriteMode::Rewrite {
                rewrite_x = x_next;
            }

            placed.push(Placed {
                ch: wrong_ch,
                correct_ch: ch,
                font: sc.font,
                x,
                y: yj,
                size,
                line: line_ys.len() - 1,
                miswrite: is_miswrite,
                angle,
                rewrite_x,
                style: sc.style.clone(),
                strikeout_style: sc.miswrite_strikeout_style,
                math: None,
            });

            x = x_next;
            i += 1;

            if is_miswrite && params.miswrite_rewrite_mode == MiswriteMode::Rewrite {
                x += sc.font.glyph_width(ch, size) + sc.word_spacing;
            }
        }
        if i == line_start_i {
            i += 1;
        }
        line_x_ends.push(x);
        y += line_spacing;
    }

    if line_ys.is_empty() {
        return Vec::new();
    }

    // 右对齐：按每行逻辑宽度平移到右边距
    let shifts: Option<Vec<f32>> = if paragraph.align == Align::Right {
        let right_x = width_f - params.right_margin;
        Some(line_x_ends.iter().map(|xe| right_x - xe).collect())
    } else {
        None
    };

    // 居中：按行计算中心偏移
    let center_shifts: Option<Vec<f32>> = if paragraph.align == Align::Center {
        let mut min_x = vec![f32::MAX; line_ys.len()];
        let mut max_x = vec![f32::MIN; line_ys.len()];
        for item in &placed {
            let w = match &item.math {
                Some(plan) => plan.width as f32 * item.size,
                None => item.font.glyph_width(item.ch, item.size),
            };
            min_x[item.line] = min_x[item.line].min(item.x);
            let mut right_w = item.x + w;
            if item.miswrite && params.miswrite_rewrite_mode == MiswriteMode::Rewrite {
                let rw = item.font.glyph_width(item.correct_ch, item.size);
                right_w = right_w.max(item.rewrite_x + rw);
            }
            max_x[item.line] = max_x[item.line].max(right_w);
        }
        Some(
            (0..line_ys.len())
                .map(|li| {
                    if min_x[li] > max_x[li] {
                        0.0
                    } else {
                        (width_f - (max_x[li] - min_x[li])) / 2.0 - min_x[li]
                    }
                })
                .collect(),
        )
    } else {
        None
    };

    // 公式行高补偿（§5.6 第 4 点）：
    // - 正文：公式不改变行距、也不移动基线（否则整篇会相对信纸横线累积错位）。
    //   公式允许上下溢出到行间空白，只在画布顶部/底部预留空间，避免墨迹被裁。
    // - 文字区域：自由盒子 + 自动撑高，保持旧行为（公式把行撑高）。
    let has_math = placed.iter().any(|p| p.math.is_some());
    let n = line_ys.len();
    let mut above = vec![0.0f32; n];
    let mut below = vec![0.0f32; n];
    if has_math {
        for item in &placed {
            if let Some(plan) = &item.math {
                let em = item.size;
                let a = (plan.height as f32 * em - item.font.ascent(em)).max(0.0);
                let d = (plan.depth as f32 * em - item.font.descent(em)).max(0.0);
                above[item.line] = above[item.line].max(a);
                below[item.line] = below[item.line].max(d);
            }
        }
    }
    let (pos_above, pos_below) = if in_region {
        (above.clone(), below.clone())
    } else {
        (vec![0.0; n], vec![0.0; n])
    };
    // 正文不移动任何行，但掩码画布要装得下溢出到首行上方 / 末行下方的公式墨迹。
    // top_pad 同时加到掩码坐标与 tops 上，两处相减后页面落点完全不变。
    let (top_pad, bottom_pad) = if in_region {
        (0.0, 0.0)
    } else {
        let top = (0..n)
            .map(|k| above[k] - line_ys[k])
            .fold(0.0f32, f32::max)
            .max(0.0);
        let bottom = (0..n)
            .map(|k| below[k] - (n - 1 - k) as f32 * line_spacing)
            .fold(0.0f32, f32::max)
            .max(0.0);
        (top, bottom)
    };
    let extra_h: f32 = top_pad
        + bottom_pad
        + pos_above.iter().zip(pos_below.iter()).map(|(a, b)| a + b).sum::<f32>();

    let mut final_y = line_ys.clone();
    {
        let mut acc = 0.0;
        for k in 0..n {
            final_y[k] = line_ys[k] + acc + pos_above[k] + top_pad;
            acc += pos_above[k] + pos_below[k];
        }
    }

    // 阶段二：按段落实际高度创建画布并绘制
    let canvas_h =
        (y + params.font_size + extra_h + 4.0 * params.line_spacing_sigma + 4.0).max(1.0) as usize;

    let mut unique_styles: Vec<PerturbStyle> = Vec::new();
    for item in &placed {
        if !unique_styles.iter().any(|s| s.matches(&item.style)) {
            unique_styles.push(item.style.clone());
        }
    }

    let mut style_masks: Vec<Vec<bool>> = vec![vec![false; width * canvas_h]; unique_styles.len()];

    for item in &placed {
        let shift = match (&shifts, &center_shifts) {
            (Some(s), _) => s[item.line],
            (None, Some(c)) => c[item.line],
            (None, None) => 0.0,
        };
        let dx = item.x + shift;
        let base_y = if has_math {
            final_y[item.line] + (item.y - line_ys[item.line])
        } else {
            item.y
        };
        let baseline_y = base_y + item.font.ascent(item.size);

        let style_idx = unique_styles
            .iter()
            .position(|s| s.matches(&item.style))
            .unwrap();
        let target_mask = &mut style_masks[style_idx];

        if let Some(plan) = &item.math {
            let (fonts, seed) = match math.as_deref() {
                Some(ctx) => (ctx.fonts, ctx.seed),
                None => (MathFonts::global(), 0),
            };
            let draw_ctx = math_render::DrawCtx {
                hand: item.font,
                fonts,
                em: item.size,
                pen_seed: seed ^ ((item.x.to_bits() as u64) << 17) ^ (item.line as u64),
                steady: item.style.is_printed(),
            };
            math_render::draw(plan, &draw_ctx, dx, baseline_y, target_mask, width, canvas_h);
            continue;
        }

        item.font.rasterize_styled(
            item.ch,
            item.size,
            dx,
            baseline_y,
            target_mask,
            width,
            canvas_h,
            item.style.printed,
        );
        if item.miswrite {
            draw_miswrite(
                target_mask,
                width,
                canvas_h,
                item.font,
                item.ch,
                item.correct_ch,
                dx,
                item.y,
                item.size,
                item.angle,
                params.miswrite_rewrite_mode == MiswriteMode::Above,
                item.strikeout_style,
                rng,
            );
            if params.miswrite_rewrite_mode == MiswriteMode::Rewrite {
                item.font.rasterize_styled(
                    item.correct_ch,
                    item.size,
                    item.rewrite_x + shift,
                    baseline_y,
                    target_mask,
                    width,
                    canvas_h,
                    item.style.printed,
                );
            }
        }
    }

    let mut combined_mask = vec![false; width * canvas_h];
    for s_mask in &style_masks {
        for (idx, &b) in s_mask.iter().enumerate() {
            if b {
                combined_mask[idx] = true;
            }
        }
    }

    let rows: Vec<bool> = combined_mask
        .chunks(width)
        .map(|r| r.iter().any(|&b| b))
        .collect();
    let bands = split_text_rows(&rows);
    let mut lines: Vec<StyledLine> = Vec::new();

    if !has_math {
        // 旧路径：按"带起点离哪条行中线近"切带 + offset 夹取。
        // 这是"不含公式逐字节不变"的保证（R3），不要合并进下面的新路径。
        let mut bi = 0usize;
        let off_max = 0.8 * line_spacing;
        for &yk in &line_ys {
            if bi < bands.len() && (bands[bi].0 as f32) < yk + line_spacing / 2.0 {
                let s0 = bands[bi].0;
                let mut e = bands[bi].1;
                bi += 1;
                while bi < bands.len() && (bands[bi].0 as f32) < yk + line_spacing / 2.0 {
                    e = bands[bi].1;
                    bi += 1;
                }
                let off_min = -0.85 * params.font_size - 0.25 * line_spacing;
                let off = ((s0 as f32 - yk).max(off_min)).min(off_max);

                let mut line_layers: Vec<StyledLayer> = Vec::new();
                for (style, s_mask) in unique_styles.iter().zip(style_masks.iter()) {
                    let slice = s_mask[s0 * width..e * width].to_vec();
                    if slice.iter().any(|&b| b) {
                        line_layers.push(StyledLayer {
                            style: style.clone(),
                            mask: slice,
                        });
                    }
                }
                let comb_slice = combined_mask[s0 * width..e * width].to_vec();
                lines.push(StyledLine {
                    mask: Some(comb_slice),
                    offset: off,
                    advance: line_spacing,
                    layers: line_layers,
                });
            } else {
                lines.push(StyledLine {
                    mask: None,
                    offset: 0.0,
                    advance: line_spacing,
                    layers: Vec::new(),
                });
            }
        }
        return lines;
    }

    // 含公式：按行盒切带（§5.6 第 6 点）。任何一条带无论记到哪一行，落点都精确。
    let tops: Vec<f32> = (0..n).map(|k| final_y[k] - pos_above[k]).collect();
    let bottoms: Vec<f32> = (0..n)
        .map(|k| final_y[k] + params.font_size + pos_below[k])
        .collect();
    let mut bounds = vec![0.0f32; n + 1];
    for k in 1..n {
        bounds[k] = (bottoms[k - 1] + tops[k]) / 2.0;
    }
    bounds[n] = canvas_h as f32;

    for k in 0..n {
        let advance = if k + 1 < n {
            tops[k + 1] - tops[k]
        } else {
            line_spacing + pos_above[k] + pos_below[k]
        };
        let lo = bounds[k].max(0.0) as usize;
        let hi = (bounds[k + 1].max(bounds[k]) as usize).min(canvas_h);
        let mut s0: Option<usize> = None;
        let mut e = 0usize;
        for (row, &inked) in rows.iter().enumerate().take(hi).skip(lo) {
            if inked {
                if s0.is_none() {
                    s0 = Some(row);
                }
                e = row + 1;
            }
        }
        let Some(s0) = s0 else {
            lines.push(StyledLine {
                mask: None,
                offset: 0.0,
                advance,
                layers: Vec::new(),
            });
            continue;
        };
        let off = s0 as f32 - tops[k];
        let mut line_layers: Vec<StyledLayer> = Vec::new();
        for (style, s_mask) in unique_styles.iter().zip(style_masks.iter()) {
            let slice = s_mask[s0 * width..e * width].to_vec();
            if slice.iter().any(|&b| b) {
                line_layers.push(StyledLayer {
                    style: style.clone(),
                    mask: slice,
                });
            }
        }
        let comb_slice = combined_mask[s0 * width..e * width].to_vec();
        lines.push(StyledLine {
            mask: Some(comb_slice),
            offset: off,
            advance,
            layers: line_layers,
        });
    }
    lines
}

/// 渲染单个段落，返回逐行 [(该行墨迹裁剪掩码, 相对该行绘制基线的偏移)]。
/// 空行对应 (None, 0.0)。画布按段落自身高度创建（不受页高裁剪）。
pub fn layout_paragraph(
    params: &HandwritingParams,
    font: &FontFace,
    rng: &mut impl Rng,
    paragraph: &Paragraph,
    width: usize,
) -> Vec<(Option<Vec<bool>>, f32)> {
    layout_paragraph_styled(params, font, None, rng, paragraph, width)
        .into_iter()
        .map(|l| (l.mask, l.offset))
        .collect()
}

/// 全部段落 → 逐行流式分页（分层样式支持），返回各页 `StyledPage`。
pub fn layout_paragraphs_styled<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    rng: &mut impl Rng,
    paragraphs: &[Paragraph],
    width: usize,
    height: usize,
) -> Vec<StyledPage> {
    layout_paragraphs_styled_with_math(
        params,
        default_font,
        font_resolver,
        rng,
        paragraphs,
        width,
        height,
        None,
    )
}

/// 全部段落 → 逐行流式分页（分层样式 + 公式支持）。
///
/// `math = None` 时与改造前完全一致（含分页的浮点运算顺序）。
#[allow(clippy::too_many_arguments)]
pub fn layout_paragraphs_styled_with_math<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    rng: &mut impl Rng,
    paragraphs: &[Paragraph],
    width: usize,
    height: usize,
    math: Option<&mut MathCtx<'_>>,
) -> Vec<StyledPage> {

    let line_spacing = params.total_line_spacing();
    let lead = line_spacing - params.font_size;
    let limit = height as f32 - params.bottom_margin - params.font_size;

    let mut all_lines: Vec<StyledLine> = Vec::new();
    let mut math = math;
    let t_layout = std::time::Instant::now();
    for (idx, para) in paragraphs.iter().enumerate() {
        if let Some(ctx) = math.as_deref_mut() {
            ctx.para = idx;
        }
        let mut lines = layout_paragraph_styled_with_math(
            params,
            default_font,
            font_resolver,
            rng,
            para,
            width,
            math.as_deref_mut(),
        );
        if lines.is_empty() {
            lines.push(StyledLine {
                mask: None,
                offset: 0.0,
                advance: line_spacing,
                layers: Vec::new(),
            });
        }
        all_lines.extend(lines);
    }
    crate::core::engine::dbg_log(
        &format!("段落逐段排版合计（{} 段 / {} 行）", paragraphs.len(), all_lines.len()),
        t_layout.elapsed().as_millis(),
    );
    let t_pages = std::time::Instant::now();

    let has_math = all_lines
        .iter()
        .any(|l| (l.advance - line_spacing).abs() > 1e-4);

    let mut pages: Vec<StyledPage> = Vec::new();
    let mut current_layers: Vec<StyledLayer> = Vec::new();
    let mut page_has_ink = false;
    let mut draw_y = params.top_margin + lead;

    if !has_math {
        for line in all_lines {
            if draw_y > limit && page_has_ink {
                pages.push(StyledPage {
                    layers: std::mem::take(&mut current_layers),
                });
                page_has_ink = false;
                draw_y = params.top_margin + lead;
            }
            copy_line_into_page(&line, draw_y, width, height, &mut current_layers, &mut page_has_ink);
            draw_y += line_spacing;
        }
    } else {
        // 含公式：`abs_y` 是"当前行盒顶在段落坐标系里的位置"，跨页不重置；
        // `page_base` 是本页第一行的盒顶，换算页内 y 只做减法（见 §5.6 第 7 点）。
        let mut abs_y = lead;
        let mut page_base = lead;
        for line in all_lines {
            let box_h = line.advance - (line_spacing - params.font_size);
            if page_has_ink
                && params.top_margin + (abs_y - page_base) + box_h > height as f32 - params.bottom_margin
            {
                pages.push(StyledPage {
                    layers: std::mem::take(&mut current_layers),
                });
                page_has_ink = false;
                page_base = abs_y;
            }
            let row0 = params.top_margin + (abs_y - page_base);
            copy_line_into_page(&line, row0, width, height, &mut current_layers, &mut page_has_ink);
            abs_y += line.advance;
        }
    }

    if page_has_ink || pages.is_empty() {
        pages.push(StyledPage {
            layers: current_layers,
        });
    }
    crate::core::engine::dbg_log("行→整页掩码分页完成", t_pages.elapsed().as_millis());
    pages
}

/// 把一行（按 `line.offset` 偏移）叠加进当前页的分层掩码。
fn copy_line_into_page(
    line: &StyledLine,
    draw_y: f32,
    width: usize,
    height: usize,
    current_layers: &mut Vec<StyledLayer>,
    page_has_ink: &mut bool,
) {
    if line.mask.is_none() {
        return;
    }
    let row0 = (draw_y + line.offset).round() as isize;
    for line_layer in &line.layers {
        let layer_idx = if let Some(pos) = current_layers
            .iter()
            .position(|l| l.style.matches(&line_layer.style))
        {
            pos
        } else {
            current_layers.push(StyledLayer {
                style: line_layer.style.clone(),
                mask: vec![false; width * height],
            });
            current_layers.len() - 1
        };

        let dst_mask = &mut current_layers[layer_idx].mask;
        for (by, row) in line_layer.mask.chunks(width).enumerate() {
            let ty = row0 + by as isize;
            if ty < 0 || ty >= height as isize {
                continue;
            }
            let dst_row = &mut dst_mask[ty as usize * width..(ty as usize + 1) * width];
            for (x, &b) in row.iter().enumerate() {
                if b {
                    dst_row[x] = true;
                    *page_has_ink = true;
                }
            }
        }
    }
}

/// 全部段落 → 逐行流式分页，返回各页前景掩码（对齐 Python `_paragraph_pages`）。
pub fn layout_paragraphs(
    params: &HandwritingParams,
    font: &FontFace,
    rng: &mut impl Rng,
    paragraphs: &[Paragraph],
    width: usize,
    height: usize,
) -> Vec<Vec<bool>> {
    layout_paragraphs_styled(params, font, None, rng, paragraphs, width, height)
        .into_iter()
        .map(|page| page.to_combined_mask(width, height))
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{MiswriteMode, TextRun, TextRunStyle};
    use rand::SeedableRng;
    use std::path::PathBuf;


    fn system_font() -> Option<PathBuf> {
        const CANDIDATES: &[&str] = &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"/System/Library/Fonts/PingFang.ttc",
            r"/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ];
        CANDIDATES.iter().map(|p| PathBuf::from(p.trim())).find(|p| p.is_file())
    }

    /// 行带内主带起点（密度法）：主带行墨迹密度高（整行汉字），错字小字带与
    /// 删除线行密度显著更低。msyh 修正到 upem 基准后小字带与主带会垂直接触
    /// （与 Python/FreeType 行为一致），不能再用"连续墨迹段"分离测量。
    fn main_band_start(band: &[bool], width: usize) -> usize {
        let density: Vec<usize> = band
            .chunks(width)
            .map(|r| r.iter().filter(|&&b| b).count())
            .collect();
        let max_d = density.iter().copied().max().unwrap_or(0);
        density
            .iter()
            .position(|&d| d * 5 >= max_d * 2)
            .unwrap_or(0)
    }

    fn params() -> HandwritingParams {
        HandwritingParams {
            text: "你好世界，测试排版。".into(),
            ..HandwritingParams::default()
        }
    }

    #[test]
    fn layout_produces_foreground_and_consumes() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = params();
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let result = layout_page(&p, &font, &mut rng, &p.text, 0, 600, 400);
        assert!(result.consumed > 0, "应消费至少一个字符");
        assert!(result.consumed <= p.text.chars().count());
        assert!(result.mask.iter().any(|&b| b), "排版应产生前景像素");
    }

    #[test]
    fn layout_respects_end_chars_wrap() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 40.0).unwrap();
        // 极窄画布：每行最多一个字符
        let mut p = params();
        p.end_chars = "".into(); // 全部字符都不可放行尾 → 每行一个字符
        p.font_size = 40.0;
        p.word_spacing = 0.0;
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.left_margin = 2.0;
        p.right_margin = 2.0;
        p.top_margin = 2.0;
        p.bottom_margin = 2.0;
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let result = layout_page(&p, &font, &mut rng, "甲乙丙丁戊己", 0, 60, 600);
        // 6 个字符应全部消费（每个字符占一行）
        assert_eq!(result.consumed, 6);
    }

    #[test]
    fn same_seed_same_layout() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = params();
        let a = layout_page(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(42), &p.text, 0, 600, 400);
        let b = layout_page(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(42), &p.text, 0, 600, 400);
        assert_eq!(a.mask, b.mask);
        assert_eq!(a.consumed, b.consumed);
    }

    fn para() -> Paragraph {
        Paragraph {
            text: "第一行文字，第二行测试。".into(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: Vec::new(),
        }
    }

    #[test]
    fn layout_paragraph_produces_lines() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let lines = layout_paragraph(&p, &font, &mut rng, &para(), 600);
        assert!(!lines.is_empty(), "应产生至少一行");
        assert!(lines.iter().any(|(m, _)| m.is_some()), "应存在非空行墨迹");
    }

    #[test]
    fn layout_paragraph_first_line_indent_only() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        let mut pa = para();
        pa.first_line_indent = 50.0;
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let lines = layout_paragraph(&p, &font, &mut rng, &pa, 600);
        let first = lines[0].0.as_ref().expect("首行应有墨迹");
        let first_min_x = first
            .chunks(600)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|&b| b))
            .flat_map(|(_, row)| row.iter().position(|&b| b))
            .min()
            .unwrap();
        assert!(first_min_x >= 50, "首行应缩进：{first_min_x}");
    }

    #[test]
    fn layout_paragraph_right_align_pushes_to_right_edge() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.right_margin = 30.0;
        let mut pa = para();
        pa.align = Align::Right;
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let lines = layout_paragraph(&p, &font, &mut rng, &pa, 600);
        let first = lines[0].0.as_ref().expect("首行应有墨迹");
        let (mut max_x, mut min_x) = (0usize, usize::MAX);
        for row in first.chunks(600) {
            for (x, &b) in row.iter().enumerate() {
                if b {
                    max_x = max_x.max(x);
                    min_x = min_x.min(x);
                }
            }
        }
        assert!(
            max_x >= 600 - 30 - 40,
            "右对齐行应贴近右缘，实际 max_x={max_x}"
        );
        assert!(min_x > 0, "右对齐行不应从左边距开始：min_x={min_x}");
    }

    #[test]
    fn layout_paragraph_empty_text_yields_no_lines() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = params();
        let mut pa = para();
        pa.text = String::new();
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        assert!(layout_paragraph(&p, &font, &mut rng, &pa, 600).is_empty());
    }

    #[test]
    fn layout_paragraphs_streams_across_pages() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        let mut paras = vec![para(), para()];
        paras[1].text = "第二段内容，足够长以触发跨页。".into();
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let pages = layout_paragraphs(&p, &font, &mut rng, &paras, 300, 250);
        // 跨平台字形度量差异可能导致行数浮动，页数也因此可能浮动，故放宽为至少两页
        assert!(pages.len() >= 2, "矮画布应产生至少两页，实际 {}", pages.len());
        assert!(pages[0].iter().any(|&b| b), "首页应有墨迹");
        assert!(pages[1].iter().any(|&b| b), "第二页应有墨迹");
    }

    /// 错字率>0 时输出应比关闭时产生更多前景（删除线/重写墨迹），
    /// 且消费额外 RNG 后同 seed 应逐像素稳定复现。错字率=0 不消耗额外 RNG
    /// 由 rate=0 短路 random_bool 结构性保证；本测试断言墨迹增量与确定性。
    #[test]
    fn miswrite_adds_ink_and_rate_zero_is_stable() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.miswrite_rate = 0.5;
        p.miswrite_rewrite_mode = MiswriteMode::Above;
        let text = "今天天气很好，我们去公园散步。".to_string();
        let a = layout_page(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &text, 0, 600, 400);
        let b = layout_page(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &text, 0, 600, 400);
        assert_eq!(a.consumed, b.consumed);
        assert_eq!(a.mask, b.mask, "同 seed 应逐像素一致");
        let ink_a = a.mask.iter().filter(|&&v| v).count();
        assert!(ink_a > 0, "应存在前景");

        // 错字率=0 时 rate=0 短路 random_bool，不消耗额外 RNG（结构性保证）；
        // 此处仅断言墨迹增量：0.5 的墨迹量大于 0.0 的墨迹量（删除线/重写增加前景）。
        let mut p0 = p.clone();
        p0.miswrite_rate = 0.0;
        let zero = layout_page(&p0, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &text, 0, 600, 400);
        assert!(
            ink_a > zero.mask.iter().filter(|&&v| v).count(),
            "错字效果应增加前景像素"
        );
    }

    /// Rewrite 模式：重写字符画在错字右侧（x 推进），墨迹分布明显更宽。
    #[test]
    fn miswrite_rewrite_mode_draws_extra_glyph() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.miswrite_rate = 1.0; // 全部字符错字 → 每个字符都重写一遍
        p.miswrite_rewrite_mode = MiswriteMode::Rewrite;
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        let text = "甲乙丙".to_string();
        let r = layout_page(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &text, 0, 600, 400);
        assert_eq!(r.consumed, 3);
        // Rewrite 模式不画上方小字：首行行顶之上不应有墨迹（只有删除线+内联重写）
        let top_ink_row = r.mask
            .chunks(600)
            .enumerate()
            .find(|(_, row)| row.iter().any(|&b| b))
            .map(|(i, _)| i)
            .unwrap();
        assert!(
            top_ink_row >= p.first_line_y() as usize,
            "Rewrite 不应在行顶上方画小字：首个墨迹行 {top_ink_row}"
        );
        // 3 个错字 + 3 个重写 = 6 个字形宽度（约 36px 每字），比只排 3 字明显更宽
        let last_ink_x = r.mask.chunks(600).flat_map(|row| row.iter().rposition(|&b| b)).max().unwrap();
        let mut p0 = p.clone();
        p0.miswrite_rate = 0.0;
        let r0 = layout_page(&p0, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &text, 0, 600, 400);
        let last_ink_x0 = r0.mask.chunks(600).flat_map(|row| row.iter().rposition(|&b| b)).max().unwrap();
        assert!(last_ink_x > last_ink_x0 + 30, "Rewrite 应把最右墨迹推到更远处：{last_ink_x} vs {last_ink_x0}");
    }

    /// 段落路径：错字率>0 增加前景；同 seed 两次渲染逐像素一致。
    #[test]
    fn paragraph_miswrite_adds_ink_and_is_deterministic() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.miswrite_rate = 0.8;
        p.miswrite_rewrite_mode = MiswriteMode::Above;
        let mut pa = para();
        pa.text = "今天天气很好，我们去公园散步。".into();
        let a = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        let b = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        assert_eq!(a.len(), b.len());
        for ((ma, _), (mb, _)) in a.iter().zip(b.iter()) {
            assert_eq!(ma, mb, "同 seed 应逐像素一致");
        }
        let ink_a: usize = a.iter().filter_map(|(m, _)| m.as_ref()).map(|m| m.iter().filter(|&&v| v).count()).sum();
        let mut p0 = p.clone();
        p0.miswrite_rate = 0.0;
        let z = layout_paragraph(&p0, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        let ink_z: usize = z.iter().filter_map(|(m, _)| m.as_ref()).map(|m| m.iter().filter(|&&v| v).count()).sum();
        assert!(ink_a > ink_z, "错字效果应增加前景像素：{ink_a} vs {ink_z}");
    }

    /// 段落路径：Above 模式首行小字带悬浮于行顶上方，行带切片起点 s0 须锚定网格
    /// （off = s0 - yk0），否则整行墨迹相对网格下移（s_main 锚点回归）。
    #[test]
    fn paragraph_miswrite_keeps_line_grid_position() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.miswrite_rate = 0.8;
        p.miswrite_rewrite_mode = MiswriteMode::Above;
        let mut pa = para();
        pa.text = "今天天气很好，我们去公园散步。".into();
        let lines = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        let (band, off) = &lines[0];
        let band = band.as_ref().expect("首行应有墨迹");
        assert!(band.iter().any(|&b| b), "首行应有墨迹");
        assert!(*off <= 0.0, "小字带顶应在网格顶或之上：off={off}");
        // 主行带位置（密度法）：主带行墨迹密度高，与小字带垂直接触时也能定位
        let main_start = main_band_start(band, 600) as f32;
        let main_top = *off + main_start;
        // 基线（错字率=0）：主内容顶的页面位置
        let mut p0 = p.clone();
        p0.miswrite_rate = 0.0;
        let base = layout_paragraph(&p0, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        let (base_band, base_off) = &base[0];
        let base_band = base_band.as_ref().expect("基线首行应有墨迹");
        let base_main_top = *base_off + main_band_start(base_band, 600) as f32;
        assert!(
            (main_top - base_main_top).abs() < 3.0,
            "错字不应移动行主体位置：off={off} main_top={main_top} base={base_main_top}"
        );
    }

    /// 段落 Rewrite 模式：重写字符紧邻错字、不被下一字符覆盖，后续字符随之右移。
    /// 旧实现只把重写画在错字后一格（被下一字符覆盖），仅最末字符的重写幸存，
    /// 最右墨迹只比单排布局多出约一个字形槽位（w+ws≈41）；修复后三个错字各
    /// 推进一槽，最右墨迹超出单排布局两个以上字形槽位。
    #[test]
    fn paragraph_miswrite_rewrite_not_covered() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.miswrite_rate = 1.0;
        p.miswrite_rewrite_mode = MiswriteMode::Rewrite;
        let mut pa = para();
        pa.text = "甲乙丙".into();
        let lines = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &pa, 600);
        let all_ink = lines.iter().filter_map(|(m, _)| m.as_ref()).collect::<Vec<_>>();
        let last_ink_x = all_ink.iter().flat_map(|m| m.chunks(600).flat_map(|row| row.iter().rposition(|&b| b))).max().unwrap();
        let mut p0 = p.clone();
        p0.miswrite_rate = 0.0;
        let base = layout_paragraph(&p0, &font, &mut rand::rngs::StdRng::seed_from_u64(7), &pa, 600);
        let base_last_x = base.iter().filter_map(|(m, _)| m.as_ref()).flat_map(|m| m.chunks(600).flat_map(|row| row.iter().rposition(|&b| b))).max().unwrap();
        assert!(
            last_ink_x > base_last_x + 60,
            "Rewrite 应把最右墨迹推到更远处：{last_ink_x} vs {base_last_x}"
        );
    }

    /// 居中段落：上方小字带必须与锚定字符同移——与左对齐渲染相比主带整体平移 c 时，
    /// 小字带相对主带的偏移应保持不变（独立居中会把小字带单独甩到行中心）。
    #[test]
    fn paragraph_center_keeps_floats_with_anchor() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.miswrite_rate = 0.15;
        p.miswrite_rewrite_mode = MiswriteMode::Above;
        let mut pa = para();
        pa.text = "今天天气很好我们去公园散步。".into();
        pa.align = Align::Center;
        let centered = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        pa.align = Align::Left;
        let left = layout_paragraph(&p, &font, &mut rand::rngs::StdRng::seed_from_u64(9), &pa, 600);
        // 首行带分析（密度法）：主带起点之上的行 = 小字带（含删除线），
        // 主带起点起 = 主带。分别求 x 范围（段序：小字带在上、主带在下）。
        let analyze = |lines: &[(Option<Vec<bool>>, f32)]| -> (f32, f32, f32, f32) {
            let band = lines[0].0.as_ref().expect("首行应有墨迹");
            let ms = main_band_start(band, 600);
            let extent = |from: usize, to: usize| -> (f32, f32) {
                let (mut min_x, mut max_x) = (usize::MAX, 0usize);
                for (x, &b) in band[from * 600..to.min(band.len() / 600) * 600].iter().enumerate() {
                    if b {
                        min_x = min_x.min(x % 600);
                        max_x = max_x.max(x % 600);
                    }
                }
                (min_x as f32, max_x as f32)
            };
            let (f_mn, f_mx) = extent(0, ms);
            let (m_mn, m_mx) = extent(ms, usize::MAX);
            (f_mn, f_mx, m_mn, m_mx)
        };
        let (fc_mn, fc_mx, mc_mn, mc_mx) = analyze(&centered);
        let (fl_mn, fl_mx, ml_mn, ml_mx) = analyze(&left);
        // 小字带应存在（主带之上有墨迹）
        assert!(
            fc_mx > fc_mn && fl_mx > fl_mn,
            "应存在小字带墨迹：centered=({fc_mn},{fc_mx}) left=({fl_mn},{fl_mx})"
        );
        // 小字带中心相对主带中心的偏移在两种对齐下应一致（锚定不随对齐改变）
        let rel_c = (fc_mn + fc_mx) / 2.0 - (mc_mn + mc_mx) / 2.0;
        let rel_l = (fl_mn + fl_mx) / 2.0 - (ml_mn + ml_mx) / 2.0;
        assert!(
            (rel_c - rel_l).abs() <= 3.0,
            "小字带应随主带同移：rel_c={rel_c} rel_l={rel_l}"
        );
    }

    #[test]
    fn test_wrong_character_generation() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let ch = '中';
        let wrong = get_wrong_char(ch, &mut rng);
        assert_ne!(ch, wrong);
        assert!(('\u{4e00}'..='\u{9fa5}').contains(&wrong));

        let ch_eng = 'A';
        let wrong_eng = get_wrong_char(ch_eng, &mut rng);
        assert_ne!(ch_eng, wrong_eng);
        assert!(wrong_eng.is_ascii_uppercase());
    }

    #[test]
    fn test_draw_bezier_line() {
        let mut mask = vec![false; 100 * 100];
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        draw_bezier_line(&mut mask, 100, 100, 10.0, 10.0, 90.0, 90.0, 2.0, 5.0, &mut rng);
        assert!(mask.iter().any(|&b| b), "draw_bezier_line should modify mask");
    }

    #[test]
    fn test_mixed_runs_layout_and_wrapping() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 30.0).unwrap();
        let p = HandwritingParams {
            font_size: 30.0,
            word_spacing: 5.0,
            line_spacing: 40.0,
            left_margin: 20.0,
            right_margin: 20.0,
            word_spacing_sigma: 0.0,
            font_size_sigma: 0.0,
            line_spacing_sigma: 0.0,
            perturb_x_sigma: 2.0,
            perturb_y_sigma: 2.0,
            perturb_theta_sigma: 0.05,
            fill: [0, 0, 0],
            ..HandwritingParams::default()
        };

        let para = Paragraph {
            text: String::new(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: vec![
                TextRun::new(
                    "【题目】",
                    TextRunStyle {
                        role_id: 1,
                        printed: true,
                        fill: Some([0, 0, 0]),
                        ..Default::default()
                    },
                ),
                TextRun::new(
                    "这是手写回答内容，足够长以至于必然会在窄画布上产生换行。",
                    TextRunStyle {
                        role_id: 0,
                        printed: false,
                        fill: Some([26, 26, 140]),
                        ..Default::default()
                    },
                ),
            ],
        };

        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let lines = layout_paragraph_styled(&p, &font, None, &mut rng, &para, 300);
        assert!(lines.len() >= 2, "长段落应产生多行，实际 {}", lines.len());

        // 首行应同时包含印刷层和手写层
        let first_line = &lines[0];
        assert_eq!(first_line.layers.len(), 2, "首行应包含印刷与手写 2 个样式层");

        let printed_layer = first_line.layers.iter().find(|l| l.style.printed).expect("应有印刷层");
        assert_eq!(printed_layer.style.fill, [0, 0, 0]);
        assert_eq!(printed_layer.style.perturb_x_sigma, 0.0);
        assert!(printed_layer.mask.iter().any(|&b| b), "印刷层应有墨迹");

        let hand_layer = first_line.layers.iter().find(|l| !l.style.printed).expect("应有手写层");
        assert_eq!(hand_layer.style.fill, [26, 26, 140]);
        assert!(hand_layer.style.perturb_x_sigma > 0.0);
        assert!(hand_layer.mask.iter().any(|&b| b), "手写层应有墨迹");
    }

    #[test]
    fn test_multi_role_and_multi_font_resolution() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 30.0).unwrap();
        let mut p = HandwritingParams {
            font_size: 30.0,
            word_spacing: 5.0,
            line_spacing: 40.0,
            fill: [0, 0, 0],
            roles: vec![
                crate::core::models::HandwritingRole {
                    id: 1,
                    name: "印刷体".into(),
                    font_path: path.to_string_lossy().into_owned(),
                    printed: true,
                    font_size: Some(28.0),
                    fill: Some([0, 0, 0]),
                    ..Default::default()
                },
                crate::core::models::HandwritingRole {
                    id: 2,
                    name: "批注".into(),
                    font_path: path.to_string_lossy().into_owned(),
                    printed: false,
                    font_size: Some(24.0),
                    fill: Some([255, 0, 0]),
                    ..Default::default()
                },
            ],
            ..HandwritingParams::default()
        };
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;

        let para = Paragraph {
            text: String::new(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: vec![
                TextRun::new("印刷标题", TextRunStyle { role_id: 1, ..Default::default() }),
                TextRun::new("红字批注", TextRunStyle { role_id: 2, ..Default::default() }),
                TextRun::new("默认手写", TextRunStyle { role_id: 0, fill: Some([0, 255, 0]), ..Default::default() }),
            ],
        };

        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let lines = layout_paragraph_styled(&p, &font, None, &mut rng, &para, 600);
        assert!(!lines.is_empty());

        let line = &lines[0];
        assert_eq!(line.layers.len(), 3, "应生成 3 个不同样式的层");

        let r1 = line.layers.iter().find(|l| l.style.fill == [0, 0, 0]).unwrap();
        assert!(r1.style.printed);

        let r2 = line.layers.iter().find(|l| l.style.fill == [255, 0, 0]).unwrap();
        assert!(!r2.style.printed);

        let r3 = line.layers.iter().find(|l| l.style.fill == [0, 255, 0]).unwrap();
        assert!(!r3.style.printed);
    }

    #[test]
    fn test_small_region_layout_produces_visible_ink() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = HandwritingParams {
            font_size: 36.0,
            line_spacing: 97.0, // 模拟页面预设的极大行间距
            left_margin: 0.0,
            right_margin: 0.0,
            top_margin: 0.0,
            bottom_margin: 0.0,
            ..HandwritingParams::default()
        };
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        // 单行矮区域：宽 200，高 44，字号 36
        let res = layout_text(&p, &font, &mut rng, "思想汇报", 0, 200, 44, true);
        assert_eq!(res.consumed, 4, "应消费全部 4 个字符");
        assert!(
            res.mask.iter().any(|&b| b),
            "矮区域 (h=44, font_size=36) 应在包围盒 [0, 44) 内部生成有效前景像素"
        );

        let has_ink_in_bounds = res.mask.chunks(200).enumerate().any(|(y, row)| {
            y < 44 && row.iter().any(|&b| b)
        });
        assert!(has_ink_in_bounds, "前景像素必须落在 [0, 44) 范围内");
    }

    #[test]
    fn test_multiline_region_renders_with_clean_line_spacing() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font_size = 30.0;
        let font = FontFace::load(&path, font_size).unwrap();
        let p = HandwritingParams {
            font_size,
            line_spacing: 12.0, // 自然行间距
            left_margin: 0.0,
            right_margin: 0.0,
            top_margin: 0.0,
            bottom_margin: 0.0,
            word_spacing_sigma: 0.0,
            line_spacing_sigma: 0.0,
            font_size_sigma: 0.0,
            ..HandwritingParams::default()
        };
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let text = "第一行测试内容\n第二行排版内容\n第三行验证内容";
        // 多行区域：宽 300，高 150，字号 30 (> 30 * 1.8 = 54)
        let res = layout_text(&p, &font, &mut rng, text, 0, 300, 150, true);
        assert_eq!(res.consumed, text.chars().count(), "多行区域应消费全部字符");

        // 统计各行的墨迹行垂直分布，验证行与行之间有清晰的分隔，无重叠
        let rows: Vec<bool> = res
            .mask
            .chunks(300)
            .map(|r| r.iter().any(|&b| b))
            .collect();
        let bands = split_text_rows(&rows);
        assert_eq!(bands.len(), 3, "3 行文本应产生 3 个独立的墨迹带，且互不重叠");
        for i in 0..bands.len() - 1 {
            let gap = bands[i + 1].0 as i32 - bands[i].1 as i32;
            assert!(gap >= 0, "相邻行之间应有正间距，无重叠像素");
        }
    }

    #[test]
    fn test_narrow_width_never_infinite_loops() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font_size = 40.0;
        let font = std::sync::Arc::new(FontFace::load(&path, font_size).unwrap());
        let p = HandwritingParams {
            font_size,
            line_spacing: 10.0,
            left_margin: 0.0,
            right_margin: 0.0,
            top_margin: 0.0,
            bottom_margin: 0.0,
            ..HandwritingParams::default()
        };
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let paragraphs = vec![Paragraph {
            text: "极窄宽度防止死循环测试".to_string(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: Vec::new(),
        }];

        // 测试段落排版在极小宽度（8px，远小于 40px 字号）下能正常终止且不卡死
        let pages = layout_paragraphs_styled(&p, &font, None, &mut rng, &paragraphs, 8, 32);
        assert!(!pages.is_empty(), "极窄宽度应正常完成排版返回页面，不发生死循环");

        // 测试文本排版在极小宽度（8px）下也能正常终止
        let res = layout_text(&p, &font, &mut rng, "极窄宽度防止死循环测试", 0, 8, 32, true);
        assert!(res.consumed > 0, "文本排版在极窄宽度下应推进消费字符");
    }

    // ---- 公式接入 ----

    fn math_ctx() -> MathCtx<'static> {
        MathCtx {
            fonts: MathFonts::global(),
            diag: Vec::new(),
            seed: 0x1234_5678,
            region: None,
            para: 0,
        }
    }

    fn para_with(text: &str) -> Paragraph {
        Paragraph {
            text: text.to_string(),
            ..Default::default()
        }
    }

    fn plain_params() -> HandwritingParams {
        let mut p = params();
        p.word_spacing_sigma = 0.0;
        p.font_size_sigma = 0.0;
        p.line_spacing_sigma = 0.0;
        p.perturb_x_sigma = 0.0;
        p.perturb_y_sigma = 0.0;
        p.perturb_theta_sigma = 0.0;
        p
    }

    /// 不含公式时，传不传 `MathCtx` 输出必须逐字节一致（零回归硬指标）。
    #[test]
    fn plain_paragraph_is_identical_with_math_ctx() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = plain_params();
        let mut ctx = math_ctx();
        let a = layout_paragraph_styled(
            &p,
            &font,
            None,
            &mut rand::rngs::StdRng::seed_from_u64(7),
            &para(),
            600,
        );
        let b = layout_paragraph_styled_with_math(
            &p,
            &font,
            None,
            &mut rand::rngs::StdRng::seed_from_u64(7),
            &para(),
            600,
            Some(&mut ctx),
        );
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.mask, y.mask);
            assert_eq!(x.offset, y.offset);
            assert_eq!(x.advance, y.advance);
        }
        assert!(ctx.diag.is_empty(), "普通文字不应产生公式诊断");
    }

    /// 行内公式 = 一个不可拆盒子：有墨迹，且不把公式行往下推（行距保持设置值）。
    #[test]
    fn inline_formula_is_one_box_and_keeps_line_pitch() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = plain_params();
        let mut ctx = math_ctx();
        let text = "第一行文字\n公式 $x^2 + \\frac{a}{b} = 0$ 结束";
        let lines = layout_paragraph_styled_with_math(
            &p,
            &font,
            None,
            &mut rand::rngs::StdRng::seed_from_u64(7),
            &para_with(text),
            600,
            Some(&mut ctx),
        );
        assert!(ctx.diag.is_empty(), "{:?}", ctx.diag);
        assert!(!lines.is_empty());
        assert!(
            lines.iter().any(|l| l.mask.is_some()),
            "公式应产生墨迹"
        );
        // 公式前后所有行的行距都必须等于设置值：公式不推动任何一行。
        for (k, line) in lines.iter().enumerate() {
            assert!(
                (line.advance - p.total_line_spacing()).abs() < 0.01,
                "第 {k} 行行距被公式改变：{} vs {}",
                line.advance,
                p.total_line_spacing()
            );
        }
    }

    /// 解析失败的公式：原样显示源码、记一条诊断，不拖垮整段。
    #[test]
    fn bad_formula_keeps_source_and_reports_diagnostic() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = plain_params();
        let mut ctx = math_ctx();
        let lines = layout_paragraph_styled_with_math(
            &p,
            &font,
            None,
            &mut rand::rngs::StdRng::seed_from_u64(7),
            &para_with(r"坏公式 $\frac{a}$ 结束"),
            600,
            Some(&mut ctx),
        );
        assert_eq!(ctx.diag.len(), 1, "应有一条公式诊断");
        assert!(ctx.diag[0].message.contains("花括号"), "{}", ctx.diag[0].message);
        assert!(lines.iter().any(|l| l.mask.is_some()), "源码仍应作为普通文字排出来");
    }

    /// 独立的 `$$…$$` 在段落里也走同一条路径。
    #[test]
    fn display_formula_renders_in_paragraph() {
        let Some(path) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let font = FontFace::load(&path, 36.0).unwrap();
        let p = plain_params();
        let mut ctx = math_ctx();
        let lines = layout_paragraph_styled_with_math(
            &p,
            &font,
            None,
            &mut rand::rngs::StdRng::seed_from_u64(11),
            &para_with(r"$$E = mc^2$$"),
            600,
            Some(&mut ctx),
        );
        assert!(ctx.diag.is_empty(), "{:?}", ctx.diag);
        assert!(lines.iter().any(|l| l.mask.is_some()));
    }
}
