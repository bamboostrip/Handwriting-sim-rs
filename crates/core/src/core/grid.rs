//! 格子对齐：按背景稿纸的格子等宽排版，并从背景图自动识别格子参数。
//!
//! 背景问题：主排版（`layout::layout_text`）是"流式"的，每个字前进
//! `字水平间距 + 字形 advance`。稿纸的格子是**固定步进**，而字形 advance 随字体
//! 变化（汉呈楷书 1em=140 → 142.19；华阳手写体每个字都不一样，35~168）。
//! 于是流式排版与印刷格子必然逐字累积错位：调一个"间距"只能让前几个字对上，
//! 越往后越歪。
//!
//! 本模块提供两条能力：
//! - [`layout_grid_text`]：等宽格排版——第 k 个字固定落在第 k 格的中心，
//!   与字形 advance 无关（格子模式下"一个字一格"是硬约束）。
//! - [`detect_grid`]：从背景图里数出格线，得到格宽 / 行步进 / 起点 / 格数，
//!   供 GUI「一键对齐格子」和 CLI `detect-grid` 使用。

use image::RgbImage;
use rand::{Rng, RngExt};
use rand_distr::{Distribution, Normal};
use serde::{Deserialize, Serialize};

use crate::core::font::FontFace;
use crate::core::layout::{
    draw_miswrite, get_wrong_char, resolve_paragraph_chars, FontResolver, LayoutResult,
    PerturbStyle, StyledLayer, StyledPage,
};
use crate::core::models::{HandwritingParams, MiswriteMode, Paragraph, StrikeoutStyle};

/// 格子排版参数（背景图**原始像素**坐标，与区域/图形同一坐标系）。
///
/// 坐标语义：第 (行, 列) 个格子的左上角为
/// `(x0 + 列 * cell_w, y0 + 行 * row_step)`。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GridLayout {
    /// 第 1 格的左边界。
    pub x0: f32,
    /// 第 1 行格子的上边界。
    pub y0: f32,
    /// 格宽 = 横向步进（相邻两字的落笔原点距离）。
    pub cell_w: f32,
    /// 行步进（相邻两行格子顶边的距离；含行间空隙）。
    pub row_step: f32,
    /// 格子高（用于把字形纵向居中；0 = 与 row_step 相同）。
    pub cell_h: f32,
    /// 每行格数；0 = 由画布宽度自动推算。
    pub cols: u32,
    /// 每页可用行数；0 = 由画布高度自动推算。
    pub rows: u32,
    /// 字形在格内居中（关掉则贴格子左边界落笔）。
    pub center: bool,
}

impl Default for GridLayout {
    fn default() -> Self {
        Self {
            x0: 0.0,
            y0: 0.0,
            cell_w: 0.0,
            row_step: 0.0,
            cell_h: 0.0,
            cols: 0,
            rows: 0,
            center: true,
        }
    }
}

impl GridLayout {
    /// 参数是否可用于排版（格宽/行步进必须为正）。
    pub fn is_usable(&self) -> bool {
        self.cell_w > 1.0 && self.row_step.max(self.cell_h) > 1.0
    }

    /// 完整参数校验（与引擎 `validate_with` / 预设载入共用同一标准）：
    /// 坐标与尺寸有限且非负、格宽/行步进可用、格数在合理范围内。
    pub fn is_valid(&self) -> bool {
        [self.x0, self.y0, self.cell_w, self.row_step, self.cell_h]
            .iter()
            .all(|v| v.is_finite())
            && self.x0 >= 0.0
            && self.y0 >= 0.0
            && self.cell_h >= 0.0
            && self.is_usable()
            && self.cols <= 500
            && self.rows <= 500
    }
}

/// 背景格子识别结果（尺寸均为背景原图像素）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GridDetection {
    /// 可直接写进参数 / 预设的格子布局。
    pub grid: GridLayout,
    /// 识别到的竖线条数（含左右边框）。
    pub vertical_lines: u32,
    /// 识别到的横线条数（含上下边框）。
    pub horizontal_lines: u32,
    /// 置信度 0~1：由线条数量与步进一致性估算，低于 0.5 建议人工核对。
    pub confidence: f32,
    /// 背景原图尺寸（宽, 高）。
    pub image_size: (u32, u32),
}

/// 格子识别时的工作宽度上限：稿纸线条是长直线，缩到这个尺寸仍能稳定定位，
/// 又能把 4200×5940 的扫描件从数秒压到几十毫秒。
const DETECT_MAX_WIDTH: u32 = 1100;

/// 把背景缩到识别尺寸（用 `thumbnail`：整数盒采样，快且不会抹掉细线）。
fn shrink_for_detect(img: &RgbImage) -> RgbImage {
    let (w, h) = img.dimensions();
    if w <= DETECT_MAX_WIDTH {
        return img.clone();
    }
    let scale = DETECT_MAX_WIDTH as f32 / w as f32;
    let nw = DETECT_MAX_WIDTH;
    let nh = ((h as f32 * scale).round() as u32).max(1);
    image::imageops::thumbnail(img, nw, nh)
}

/// 一行/一列是否算"格线像素"：明显暗于纸面的像素（红/蓝/灰/黑线都满足）。
fn is_rule_pixel(r: u8, g: u8, b: u8) -> bool {
    let lum = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    lum < 205.0
}

/// 纵/横方向的线条得分：[0] 列得分、[1] 行得分（按缩略图坐标系）。
fn line_scores(img: &RgbImage) -> (Vec<u32>, Vec<u32>) {
    let (w, h) = img.dimensions();
    let mut cols = vec![0u32; w as usize];
    let mut rows = vec![0u32; h as usize];
    for y in 0..h {
        for x in 0..w {
            let p = img.get_pixel(x, y).0;
            if is_rule_pixel(p[0], p[1], p[2]) {
                cols[x as usize] += 1;
                rows[y as usize] += 1;
            }
        }
    }
    (cols, rows)
}

/// 在一维得分里挑线：局部极大 + 过阈值，然后把相邻列/行合并成一条线的中心。
fn pick_lines(scores: &[u32], span: u32) -> Vec<f32> {
    let min_score = (span as f32 * 0.25).max(2.0);
    let mut centers = Vec::new();
    let mut i = 0usize;
    let n = scores.len();
    while i < n {
        if scores[i] as f32 >= min_score {
            let mut j = i;
            while j + 1 < n && scores[j + 1] as f32 >= min_score {
                j += 1;
            }
            // 取该段里得分最高的一小段作为线心（粗线跨 2~4 像素）
            let mut best = i;
            for k in i..=j {
                if scores[k] > scores[best] {
                    best = k;
                }
            }
            centers.push(best as f32);
            i = j + 1;
        } else {
            i += 1;
        }
    }
    centers
}

/// 取相邻间距的中位数。
fn median_gap(centers: &[f32]) -> f32 {
    if centers.len() < 2 {
        return 0.0;
    }
    let mut gaps: Vec<f32> = centers.windows(2).map(|w| w[1] - w[0]).filter(|g| *g > 1.0).collect();
    if gaps.is_empty() {
        return 0.0;
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    gaps[gaps.len() / 2]
}

/// 从线心序列里挑出等间距的那一撮（抵掉印章、页眉标题等杂线）。
///
/// 逐根向前对齐：与上一根的距离要么≈一个步进（正常），要么≈k 个步进
/// （中间漏了一两根线，允许重新咬合），否则丢弃。返回 `(线心, 格线序号)`：
/// 序号按步进累加，漏线时跳号，后续算 pitch / 格数都按序号而不是"检测到的根数"，
/// 否则漏一根线会让格宽变大、列数少一。
fn regular_run(centers: &[f32], pitch: f32) -> Vec<(f32, u32)> {
    if centers.len() < 2 || pitch <= 1.0 {
        return Vec::new();
    }
    let mut best: Vec<(f32, u32)> = Vec::new();
    // 前 3 根任一都可能是网格起点（前面可能有边框/印章线）
    for start in 0..centers.len().min(3) {
        let mut run = vec![(centers[start], 0u32)];
        let mut last = centers[start];
        let mut index = 0u32;
        for &c in &centers[start + 1..] {
            let d = c - last;
            if d <= pitch * 0.5 {
                continue;
            }
            let k = (d / pitch).round().max(1.0);
            if (d - k * pitch).abs() <= pitch * 0.2 {
                index += k as u32;
                run.push((c, index));
                last = c;
            }
        }
        if run.len() > best.len() {
            best = run;
        }
    }
    best
}

/// 最小二乘拟合 `y = intercept + slope * x`，返回 (intercept, slope, 最大残差)。
fn fit_line(points: &[(f32, f32)]) -> Option<(f32, f32, f32)> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f32;
    let mean_x = points.iter().map(|p| p.0).sum::<f32>() / n;
    let mean_y = points.iter().map(|p| p.1).sum::<f32>() / n;
    let denom: f32 = points.iter().map(|p| (p.0 - mean_x).powi(2)).sum();
    if denom <= 1e-6 {
        return None;
    }
    let slope = points
        .iter()
        .map(|p| (p.0 - mean_x) * (p.1 - mean_y))
        .sum::<f32>()
        / denom;
    let intercept = mean_y - slope * mean_x;
    let max_res = points
        .iter()
        .map(|p| (p.1 - (intercept + slope * p.0)).abs())
        .fold(0.0f32, f32::max);
    Some((intercept, slope, max_res))
}

/// 线心序列是否落在一张**等距**网格上。
///
/// 返回 `(x0, pitch, intervals, detected_lines, max_residual)`；intervals 是首末
/// 线之间的格数（漏线也能按序号还原），pitch 用最小二乘拟合而不是端点相除。
/// 残差超过步进 8%（至少 1.5 缩略图像素）说明格线本身不等距（手绘/表格线），
/// 用均匀格距硬排只会越往后越歪，直接判定识别失败。
fn grid_from_centers(centers: &[f32]) -> Option<(f32, f32, u32, usize, f32)> {
    let pitch = median_gap(centers);
    if pitch <= 1.0 {
        return None;
    }
    let run = regular_run(centers, pitch);
    if run.len() < 4 {
        return None;
    }
    let intervals = run.last()?.1;
    if intervals == 0 {
        return None;
    }
    let pts: Vec<(f32, f32)> = run.iter().map(|&(c, idx)| (idx as f32, c)).collect();
    let (x0, fitted_pitch, max_res) = fit_line(&pts)?;
    if fitted_pitch <= 1.0 || max_res > (fitted_pitch * 0.08).max(1.5) {
        return None;
    }
    // 紧贴画布边缘的格子（x=0）拟合截距可能是 -0.x，夹回 0，避免返回负坐标让参数校验失败。
    Some((x0.max(0.0), fitted_pitch, intervals, run.len(), max_res))
}

/// 线段中心：给定相邻两条横线之间的带，判断它是不是"格子行"（竖线贯穿该带）。
fn band_is_cell(img: &RgbImage, xs: &[f32], y0: u32, y1: u32) -> bool {
    if y1 <= y0 + 1 || xs.is_empty() {
        return false;
    }
    let y_mid = ((y0 + y1) / 2).min(img.height().saturating_sub(1));
    let mut hit = 0usize;
    let mut seen = 0usize;
    for &x in xs {
        let xi = x.round();
        if xi < 0.0 || xi as u32 >= img.width() {
            continue;
        }
        seen += 1;
        // 线条可能 1~2 px 宽，左右各探 2 px
        let x0 = (xi as i64 - 2).max(0) as u32;
        let x1 = (xi as i64 + 2).min(img.width() as i64 - 1) as u32;
        let mut found = false;
        for xx in x0..=x1 {
            let p = img.get_pixel(xx, y_mid).0;
            if is_rule_pixel(p[0], p[1], p[2]) {
                found = true;
                break;
            }
        }
        if found {
            hit += 1;
        }
    }
    seen > 0 && hit * 100 >= seen * 60
}

/// 从背景图识别稿纸格子。
///
/// 返回 `None`：没找到成规模、等间距的格线（纯白纸、信纸只有横线、
/// 或背景是照片/花纹）。此时 GUI 应提示用户手填格子参数。
pub fn detect_grid(img: &RgbImage) -> Option<GridDetection> {
    let (src_w, src_h) = img.dimensions();
    if src_w < 40 || src_h < 40 {
        return None;
    }
    let small = shrink_for_detect(img);
    let (w, h) = small.dimensions();
    // 缩略图宽高各自四舍五入，纵向必须用独立的缩放比例，否则页底坐标会累积偏差。
    let scale_x = src_w as f32 / w as f32;
    let scale_y = src_h as f32 / h as f32;

    let (col_scores, row_scores) = line_scores(&small);
    let xs = pick_lines(&col_scores, h);
    let ys = pick_lines(&row_scores, w);

    let (x0_s, pitch_x, cols, detected_x, max_res_x) = grid_from_centers(&xs)?;
    if cols < 5 {
        return None;
    }
    if ys.len() < 4 {
        return None;
    }
    let n_y = ys.len();
    let xs_kept: Vec<f32> = regular_run(&xs, pitch_x)
        .into_iter()
        .map(|(c, _)| c)
        .collect();

    // 逐条横带判定：带内有竖线 = 格子行；没有 = 行间空隙。
    // 这样不依赖"间隙交替"的假设，也天然跳过页眉边框、装订线之类的杂线。
    let mut cell_bands: Vec<(f32, f32)> = Vec::new();
    for pair in ys.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b - a < 4.0 {
            continue;
        }
        if band_is_cell(&small, &xs_kept, a.round() as u32, b.round() as u32) {
            cell_bands.push((a, b));
        }
    }

    // 横向同样要求等距：行顶线位置最小二乘拟合，残差过大（手绘/表格线不均）
    // 或格高忽大忽小都判识别失败，避免"中位数步进"把字逐行排歪。
    let (cell_h_s, row_step_s, rows_fit, y0_s, max_res_y) = if cell_bands.len() >= 2 {
        let tops: Vec<f32> = cell_bands.iter().map(|b| b.0).collect();
        let pitch_y0 = median_gap(&tops);
        if pitch_y0 <= 1.0 {
            return None;
        }
        let run = regular_run(&tops, pitch_y0);
        if run.len() < 2 {
            return None;
        }
        let intervals = run.last()?.1;
        if intervals == 0 {
            return None;
        }
        let pts: Vec<(f32, f32)> = run.iter().map(|&(c, idx)| (idx as f32, c)).collect();
        let (y0_fit, step, max_res) = fit_line(&pts)?;
        let y0_fit = y0_fit.max(0.0);
        if step <= 1.0 || max_res > (step * 0.08).max(1.5) {
            return None;
        }
        let mut heights: Vec<f32> = cell_bands
            .iter()
            .filter(|(a, _)| run.iter().any(|&(c, _)| (c - *a).abs() < 0.01))
            .map(|(a, b)| b - a)
            .collect();
        if heights.is_empty() {
            heights = cell_bands.iter().map(|(a, b)| b - a).collect();
        }
        heights.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let cell_h = heights[heights.len() / 2];
        if cell_h <= 1.0 {
            return None;
        }
        let max_h_dev = heights
            .iter()
            .map(|h| (h - cell_h).abs())
            .fold(0.0f32, f32::max);
        if max_h_dev > (cell_h * 0.15).max(2.0) {
            return None;
        }
        (cell_h, step, intervals + 1, y0_fit, max_res)
    } else {
        // 没有"格子行"特征（纯方格纸：每条横带都有竖线，或竖线太淡）
        // → 直接按横线间距当行步进（同样要等距）。
        let pitch_y = median_gap(&ys);
        if pitch_y <= 1.0 {
            return None;
        }
        let run = regular_run(&ys, pitch_y);
        if run.len() < 4 {
            return None;
        }
        let intervals = run.last()?.1;
        if intervals == 0 {
            return None;
        }
        let pts: Vec<(f32, f32)> = run.iter().map(|&(c, idx)| (idx as f32, c)).collect();
        let (y0_fit, step, max_res) = fit_line(&pts)?;
        let y0_fit = y0_fit.max(0.0);
        if step <= 1.0 || max_res > (step * 0.08).max(1.5) {
            return None;
        }
        (step, step, intervals, y0_fit, max_res)
    };

    // 只保留完整落在画布内的格子行：被页边裁掉的半行不能"消费了字符却画不出来"。
    let avail = h as f32 - y0_s - cell_h_s;
    if avail < 0.0 {
        return None;
    }
    let max_fit_rows = (avail / row_step_s).floor() as i64 + 1;
    let rows = rows_fit.min(max_fit_rows.max(0) as u32);
    if rows == 0 {
        return None;
    }

    // 回到原图坐标
    let cell_w = pitch_x * scale_x;
    let cell_h = cell_h_s * scale_y;
    let row_step = row_step_s * scale_y;
    if cell_w < 8.0 || row_step < 8.0 {
        return None;
    }

    // 置信度：线条够多 + 格高/行步进比例合理 + 纵横向等距拟合残差小
    let line_factor = ((detected_x.min(24) as f32 - 5.0) / 15.0).clamp(0.0, 1.0);
    let ratio = if cell_h_s > 0.0 { (row_step_s / cell_h_s).min(cell_h_s / row_step_s) } else { 0.0 };
    let regularity =
        1.0 - (max_res_x / pitch_x).max(max_res_y / row_step_s) / 0.08;
    let confidence =
        (0.6 * line_factor + 0.2 * ratio + 0.2 * regularity.clamp(0.0, 1.0)).clamp(0.0, 1.0);

    Some(GridDetection {
        grid: GridLayout {
            x0: (x0_s * scale_x).max(0.0),
            y0: (y0_s * scale_y).max(0.0),
            cell_w,
            row_step,
            cell_h,
            cols,
            rows,
            center: true,
        },
        vertical_lines: detected_x as u32,
        horizontal_lines: n_y as u32,
        confidence,
        image_size: (src_w, src_h),
    })
}

/// 收尾标点（不允许出现在行首）。除预设的 `end_chars` 外，常见全角收尾标点
/// 一律按此处理——作文纸惯例是把行首标点挤进上一行末格（一格最多挤一个，
/// 连续第二个收尾标点仍会另起一行）。
fn is_closing_punct(ch: char, end_chars: &str) -> bool {
    const COMMON: &str = "，。、；：！？）》」』】”’…—·";
    end_chars.contains(ch) || COMMON.contains(ch)
}

/// 一页格子排版的实际几何：格宽/格高/行步进与按画布裁剪后的列数/行数。
struct GridMetrics {
    cell_w: f32,
    cell_h: f32,
    row_step: f32,
    cols: usize,
    rows: usize,
}

fn grid_metrics(grid: &GridLayout, width: usize, height: usize) -> Option<GridMetrics> {
    if !grid.is_usable() {
        return None;
    }
    let cell_w = grid.cell_w.max(1.0);
    let cell_h = if grid.cell_h > 1.0 { grid.cell_h } else { 0.0 };
    let row_step = if grid.row_step > 1.0 {
        grid.row_step
    } else if cell_h > 1.0 {
        cell_h
    } else {
        cell_w
    };
    let cell_h = if cell_h > 1.0 { cell_h } else { row_step };
    // 可用格数按画布边界裁剪（留 1px 浮点容差，保证预览降采样与导出判定一致）：
    // 显式/自动格数都不能超出画布，否则会出现"字符被消费了但根本没画出来"。
    const FIT_EPS: f32 = 1.0;
    let usable_cols = if width as f32 + FIT_EPS >= grid.x0 + cell_w {
        (((width as f32 + FIT_EPS - grid.x0) / cell_w).floor() as usize).max(1)
    } else {
        0
    };
    let usable_rows = if height as f32 + FIT_EPS >= grid.y0 + cell_h {
        (((height as f32 + FIT_EPS - grid.y0 - cell_h) / row_step).floor() as usize) + 1
    } else {
        0
    };
    let cols = if grid.cols > 0 {
        (grid.cols as usize).min(usable_cols)
    } else {
        usable_cols
    };
    let rows = if grid.rows > 0 {
        (grid.rows as usize).min(usable_rows)
    } else {
        usable_rows
    };
    if cols == 0 || rows == 0 {
        return None;
    }
    Some(GridMetrics {
        cell_w,
        cell_h,
        row_step,
        cols,
        rows,
    })
}

/// 按格子排版一页：第 k 个字符固定落在第 k 个格子中心。
///
/// 与 [`crate::core::layout::layout_text`] 的差别：
/// - 前进量是 `cell_w`（格宽），不是"字形 advance + 字距"；
/// - 纵向按 `row_step` 走行、按 `cell_h` 居中，不受 `line_spacing` 影响；
/// - 行内溢出由 `cols` 决定，且不会为了塞字压缩格距。
///
/// 换行符、字号扰动、写错字（右上方重写 / 后一格重写）保留；字距/行距扰动
/// 在格子模式下不生效——它们正是破坏对齐的噪声源。
#[allow(clippy::too_many_arguments)]
pub fn layout_grid_text(
    params: &HandwritingParams,
    font: &FontFace,
    rng: &mut impl Rng,
    text: &str,
    start: usize,
    width: usize,
    height: usize,
    grid: &GridLayout,
) -> LayoutResult {
    let mut mask = vec![false; width * height];
    let chars: Vec<char> = text.chars().collect();
    if start >= chars.len() || !grid.is_usable() {
        return LayoutResult { mask, consumed: start };
    }

    let Some(GridMetrics {
        cell_w,
        cell_h,
        row_step,
        cols,
        rows,
    }) = grid_metrics(grid, width, height)
    else {
        return LayoutResult { mask, consumed: start };
    };

    let normal_font = Normal::new(0.0, f64::from(params.font_size_sigma)).unwrap();
    let normal_strike = Normal::new(0.0, 0.15).unwrap();
    let end_chars = params.end_chars.as_str();

    let text_len = chars.len();
    let mut i = start;
    let mut row = 0usize;
    let mut col = 0usize;
    // 本行末格是否已经挤进一个收尾标点（一格最多一个）
    let mut row_squeezed = false;

    loop {
        if i >= text_len || row >= rows {
            break;
        }
        // 先处理显式换行，再判断行满：一行刚好放满时，紧随其后的 `\n`
        // 只是结束这一行，不能先按"行满"换一次行、再被 `\n` 换一次
        // （那样会白跳一整行，后面的字全部错位）。
        let ch = chars[i];
        if ch == '\r' {
            // CRLF / 旧 Mac 换行：`\r` 不占格，紧跟的 `\n` 才换行。
            i += 1;
            continue;
        }
        if ch == '\n' {
            i += 1;
            row += 1;
            col = 0;
            row_squeezed = false;
            continue;
        }
        if col >= cols {
            // 行满：收尾标点不另起一行，挤进本行末格右半（作文纸惯例）。
            // 否则「，」会落在下一行第一格，看起来像漏字/排版错误。
            if !row_squeezed && i < text_len {
                let c = ch;
                if is_closing_punct(c, end_chars) {
                    let size = params.font_size.max(1.0);
                    let cell_x = grid.x0 + (cols - 1) as f32 * cell_w;
                    let cell_y = grid.y0 + row as f32 * row_step;
                    let ascent = font.ascent(size);
                    let descent = font.descent(size);
                    let baseline = cell_y + cell_h * 0.5 + (ascent - descent) * 0.5;
                    let advance = font.glyph_width(c, size);
                    // 格心再右移 1/4 格：标点墨迹窄，仍在格内，视觉上贴住前一个字
                    let pen_x = cell_x + (cell_w - advance) * 0.5 + cell_w * 0.25;
                    font.rasterize(c, size, pen_x.round(), baseline, &mut mask, width, height);
                    i += 1;
                    row_squeezed = true;
                    continue;
                }
            }
            row += 1;
            col = 0;
            row_squeezed = false;
            continue;
        }

        // 字号扰动（格子模式保留：字大一点小一点仍居格心）
        let mut size = params.font_size;
        if params.font_size_sigma > 0.0 {
            size = (params.font_size + normal_font.sample(rng) as f32).round();
        }
        let size = size.max(1.0);

        let cell_x = grid.x0 + col as f32 * cell_w;
        let cell_y = grid.y0 + row as f32 * row_step;
        let ascent = font.ascent(size);
        let descent = font.descent(size);
        // 字形排版盒（ascent..descent）在格子里垂直居中
        let baseline = cell_y + cell_h * 0.5 + (ascent - descent) * 0.5;

        // 写错字：判定与绘制沿用流式排版的实现，只是落点换成格心
        let mut is_miswrite = false;
        let mut draw_ch = ch;
        let mut angle = 0.0;
        if params.miswrite_rate > 0.0 && rng.random_bool(f64::from(params.miswrite_rate)) {
            is_miswrite = true;
            draw_ch = get_wrong_char(ch, rng);
            angle = normal_strike.sample(rng) as f32;
        }

        let advance = font.glyph_width(draw_ch, size);
        let pen_x = if grid.center {
            cell_x + (cell_w - advance) * 0.5
        } else {
            cell_x
        };
        font.rasterize(draw_ch, size, pen_x.round(), baseline, &mut mask, width, height);
        let y_top = baseline - ascent;

        i += 1;
        col += 1;

        if is_miswrite {
            match params.miswrite_rewrite_mode {
                MiswriteMode::Above => {
                    draw_miswrite(
                        &mut mask,
                        width,
                        height,
                        font,
                        draw_ch,
                        ch,
                        pen_x,
                        y_top,
                        size,
                        angle,
                        true,
                        params.miswrite_strikeout_style,
                        rng,
                    );
                }
                MiswriteMode::Rewrite => {
                    // 后文重写：占掉下一格，正字写在格心
                    draw_miswrite(
                        &mut mask,
                        width,
                        height,
                        font,
                        draw_ch,
                        ch,
                        pen_x,
                        y_top,
                        size,
                        angle,
                        false,
                        params.miswrite_strikeout_style,
                        rng,
                    );
                    // 正字占下一格：这是同一个字符的重写，不额外消费输入文字，
                    // 只挤掉本页后面的一个格位（与流式排版一致）。
                    let (nx, ny) = if col >= cols {
                        (0usize, row + 1)
                    } else {
                        (col, row)
                    };
                    if ny < rows {
                        let cx = grid.x0 + nx as f32 * cell_w;
                        let cy = grid.y0 + ny as f32 * row_step;
                        let c_base = cy + cell_h * 0.5 + (ascent - descent) * 0.5;
                        let c_adv = font.glyph_width(ch, size);
                        let c_pen = if grid.center { cx + (cell_w - c_adv) * 0.5 } else { cx };
                        font.rasterize(ch, size, c_pen.round(), c_base, &mut mask, width, height);
                        if ny != row {
                            row_squeezed = false;
                        }
                        row = ny;
                        col = nx + 1;
                    }
                }
            }
        }
        if i >= text_len {
            break;
        }
    }

    LayoutResult { mask, consumed: i }
}

/// 段落版的格子排版：把每段 runs 解析成带样式的字符后，同样"一字一格"。
///
/// - 每段从新行第一格开始，段内 `\n` 换行；段内放不下按列数折行；
/// - 角色 / 打印体 / 字体 / 字号 / 颜色沿用段落 runs 的解析结果（与普通段落
///   排版共用 [`resolve_paragraph_chars`]），每页按样式分层返回；
/// - 段落对齐与首行缩进不参与：格子模式下格位是硬约束，所有段都从行首格开始；
/// - 与纯文本格子排版一致，不识别 `$…$` 公式（`$` 按普通字符占格）；
/// - 收尾标点挤末格、字号扰动、写错字（含重写占下一格）行为与纯文本格子一致。
#[allow(clippy::too_many_arguments)]
pub fn layout_grid_paragraphs_styled<'f>(
    params: &HandwritingParams,
    default_font: &'f FontFace,
    font_resolver: Option<&FontResolver<'_, 'f>>,
    rng: &mut impl Rng,
    paragraphs: &[Paragraph],
    width: usize,
    height: usize,
    grid: &GridLayout,
) -> Vec<StyledPage> {
    if paragraphs.is_empty() {
        return Vec::new();
    }
    let Some(GridMetrics {
        cell_w,
        cell_h,
        row_step,
        cols,
        rows,
    }) = grid_metrics(grid, width, height)
    else {
        return Vec::new();
    };

    struct GridPlaced<'a> {
        ch: char,
        correct_ch: char,
        font: &'a FontFace,
        size: f32,
        style: PerturbStyle,
        row: usize,
        col: usize,
        squeezed: bool,
        miswrite: bool,
        angle: f32,
        strikeout_style: StrikeoutStyle,
    }

    let end_chars = params.end_chars.as_str();
    let normal_strike = Normal::new(0.0, 0.15).unwrap();
    let mut placed: Vec<GridPlaced<'f>> = Vec::new();
    let mut row = 0usize;
    let mut col = 0usize;
    let mut row_squeezed = false;
    let mut first_para = true;

    for para in paragraphs {
        if !first_para {
            // 新段落另起一行；上一段刚好写满时与自然折行重合，不会多空一行。
            row += 1;
            col = 0;
            row_squeezed = false;
        }
        first_para = false;
        let resolved = resolve_paragraph_chars(params, default_font, font_resolver, para, None);
        for sc in resolved {
            let ch = sc.ch;
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                row += 1;
                col = 0;
                row_squeezed = false;
                continue;
            }
            if col >= cols {
                // 行满：收尾标点挤进本行末格右半（与纯文本格子排版一致）。
                if !row_squeezed && is_closing_punct(ch, end_chars) {
                    let size = sc.font_size.max(1.0);
                    placed.push(GridPlaced {
                        ch,
                        correct_ch: ch,
                        font: sc.font,
                        size,
                        style: sc.style.clone(),
                        row,
                        col: cols - 1,
                        squeezed: true,
                        miswrite: false,
                        angle: 0.0,
                        strikeout_style: sc.miswrite_strikeout_style,
                    });
                    row_squeezed = true;
                    continue;
                }
                row += 1;
                col = 0;
                row_squeezed = false;
            }

            // 字号扰动保留：字大一点小一点仍居格心。
            let mut size = sc.font_size;
            if sc.font_size_sigma > 0.0 {
                let dist = Normal::new(0.0, f64::from(sc.font_size_sigma)).unwrap();
                size = (size + dist.sample(rng) as f32).round();
            }
            let size = size.max(1.0);

            let mut is_miswrite = false;
            let mut draw_ch = ch;
            let mut angle = 0.0;
            if sc.miswrite_rate > 0.0 && rng.random_bool(f64::from(sc.miswrite_rate)) {
                is_miswrite = true;
                draw_ch = get_wrong_char(ch, rng);
                angle = normal_strike.sample(rng) as f32;
            }

            placed.push(GridPlaced {
                ch: draw_ch,
                correct_ch: ch,
                font: sc.font,
                size,
                style: sc.style.clone(),
                row,
                col,
                squeezed: false,
                miswrite: is_miswrite,
                angle,
                strikeout_style: sc.miswrite_strikeout_style,
            });
            col += 1;

            if is_miswrite && params.miswrite_rewrite_mode == MiswriteMode::Rewrite {
                // 后文重写：正字单独占下一格（与纯文本格子的重写语义一致）。
                if col >= cols {
                    row += 1;
                    col = 0;
                    row_squeezed = false;
                }
                placed.push(GridPlaced {
                    ch,
                    correct_ch: ch,
                    font: sc.font,
                    size,
                    style: sc.style,
                    row,
                    col,
                    squeezed: false,
                    miswrite: false,
                    angle: 0.0,
                    strikeout_style: sc.miswrite_strikeout_style,
                });
                col += 1;
            }
        }
    }

    if placed.is_empty() {
        return vec![StyledPage { layers: Vec::new() }];
    }

    // 全局行号 → 页内行号；每页最多 rows 行（已按画布裁剪）。
    let page_count = placed.iter().map(|p| p.row).max().unwrap_or(0) / rows + 1;
    let mut page_items: Vec<Vec<&GridPlaced<'f>>> = vec![Vec::new(); page_count];
    for item in &placed {
        page_items[item.row / rows].push(item);
    }

    let mut pages = Vec::with_capacity(page_count);
    for (page_index, items) in page_items.into_iter().enumerate() {
        let mut unique_styles: Vec<PerturbStyle> = Vec::new();
        for item in &items {
            if !unique_styles
                .iter()
                .any(|s| s.matches(&item.style))
            {
                unique_styles.push(item.style.clone());
            }
        }
        let mut style_masks: Vec<Vec<bool>> =
            vec![vec![false; width * height]; unique_styles.len()];
        for item in items {
            let local_row = item.row - page_index * rows;
            let cell_x = grid.x0 + item.col as f32 * cell_w;
            let cell_y = grid.y0 + local_row as f32 * row_step;
            let ascent = item.font.ascent(item.size);
            let descent = item.font.descent(item.size);
            let baseline = cell_y + cell_h * 0.5 + (ascent - descent) * 0.5;
            let advance = item.font.glyph_width(item.ch, item.size);
            let pen_x = if item.squeezed {
                // 格心再右移 1/4 格，贴近前一个字（同纯文本格子）。
                cell_x + (cell_w - advance) * 0.5 + cell_w * 0.25
            } else if grid.center {
                cell_x + (cell_w - advance) * 0.5
            } else {
                cell_x
            };
            let style_idx = unique_styles
                .iter()
                .position(|s| s.matches(&item.style))
                .unwrap();
            let mask = &mut style_masks[style_idx];
            item.font.rasterize_styled(
                item.ch,
                item.size,
                pen_x.round(),
                baseline,
                mask,
                width,
                height,
                item.style.printed,
            );
            if item.miswrite {
                draw_miswrite(
                    mask,
                    width,
                    height,
                    item.font,
                    item.ch,
                    item.correct_ch,
                    pen_x,
                    baseline - ascent,
                    item.size,
                    item.angle,
                    params.miswrite_rewrite_mode == MiswriteMode::Above,
                    item.strikeout_style,
                    rng,
                );
            }
        }
        let layers = unique_styles
            .into_iter()
            .zip(style_masks)
            .filter_map(|(style, mask)| {
                mask.iter()
                    .any(|&b| b)
                    .then_some(StyledLayer { style, mask })
            })
            .collect();
        pages.push(StyledPage { layers });
    }
    pages
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    use super::*;
    use crate::core::font::FontFace;
    use crate::core::models::{HandwritingParams, Paragraph, TextRun, TextRunStyle};

    /// 造一张"作文纸"：白底 + 红色格子行 + 行间空隙。
    fn essay_paper(w: u32, h: u32, cell: u32, gap: u32) -> RgbImage {
        let mut img = RgbImage::from_pixel(w, h, image::Rgb([252, 252, 248]));
        let red = image::Rgb([180, 60, 60]);
        let x0 = 20u32;
        let cols = (w - 2 * x0) / cell;
        let mut y = 20u32;
        while y + cell < h {
            for i in 0..=cols {
                let x = x0 + i * cell;
                for yy in y..=y + cell {
                    img.put_pixel(x.min(w - 1), yy.min(h - 1), red);
                }
            }
            for yy in [y, y + cell] {
                for x in x0..=x0 + cols * cell {
                    img.put_pixel(x.min(w - 1), yy.min(h - 1), red);
                }
            }
            y += cell + gap;
        }
        img
    }

    #[test]
    fn detects_essay_grid_pitch_and_origin() {
        let img = essay_paper(620, 900, 50, 30);
        let det = detect_grid(&img).expect("应识别出格子");
        assert!((det.grid.cell_w - 50.0).abs() < 1.5, "格宽 {:?}", det.grid.cell_w);
        assert!((det.grid.cell_h - 50.0).abs() < 1.5, "格高 {:?}", det.grid.cell_h);
        assert!((det.grid.row_step - 80.0).abs() < 2.0, "行步进 {:?}", det.grid.row_step);
        assert!((det.grid.x0 - 20.0).abs() < 1.5, "起点 x {:?}", det.grid.x0);
        assert!((det.grid.y0 - 20.0).abs() < 1.5, "起点 y {:?}", det.grid.y0);
        assert!(det.grid.cols >= 10, "格数 {:?}", det.grid.cols);
        assert!(det.confidence > 0.4, "置信度 {:?}", det.confidence);
    }

    #[test]
    fn rejects_plain_paper_and_ruled_lines() {
        let blank = RgbImage::from_pixel(600, 800, image::Rgb([253, 253, 250]));
        assert!(detect_grid(&blank).is_none(), "纯白纸不应识别成格子");

        // 只有横线的信纸
        let mut ruled = blank.clone();
        for y in (40..780).step_by(60) {
            for x in 0..600 {
                ruled.put_pixel(x, y, image::Rgb([120, 150, 200]));
            }
        }
        assert!(detect_grid(&ruled).is_none(), "只有横线时不能当作方格纸");
    }

    fn test_font() -> Option<FontFace> {
        for path in [
            r"C:\Windows\Fonts\simkai.ttf",
            r"C:\Windows\Fonts\msyh.ttc",
            "/System/Library/Fonts/PingFang.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ] {
            if std::path::Path::new(path).is_file() {
                return FontFace::load(std::path::Path::new(path), 32.0).ok();
            }
        }
        None
    }

    #[test]
    fn grid_layout_puts_each_char_in_its_own_cell() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let mut params = HandwritingParams {
            font_size: 40.0,
            word_spacing: 0.0,
            line_spacing: 0.0,
            font_size_sigma: 0.0,
            ..Default::default()
        };
        params.fill = [0, 0, 0];
        let grid = GridLayout {
            x0: 10.0,
            y0: 10.0,
            cell_w: 50.0,
            row_step: 80.0,
            cell_h: 50.0,
            cols: 3,
            rows: 2,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(7);
        let (w, h) = (200usize, 200usize);
        let res = layout_grid_text(&params, &font, &mut rng, "永国中一", 0, w, h, &grid);
        assert_eq!(res.consumed, 4);
        // 逐格统计墨迹重心：第 k 个字的重心应落在第 k 格
        let cells = [(0usize, 0usize), (1, 0), (2, 0), (0, 1)];
        for (k, (cx, cy)) in cells.iter().enumerate() {
            let mut sx = 0.0;
            let mut sy = 0.0;
            let mut n = 0.0;
            for y in 0..h {
                for x in 0..w {
                    if !res.mask[y * w + x] {
                        continue;
                    }
                    let gx = x as f32 - (grid.x0 + *cx as f32 * grid.cell_w);
                    let gy = y as f32 - (grid.y0 + *cy as f32 * grid.row_step);
                    if gx >= 0.0 && gx < grid.cell_w && gy >= 0.0 && gy < grid.cell_h {
                        sx += x as f32;
                        sy += y as f32;
                        n += 1.0;
                    }
                }
            }
            let _ = k;
            assert!(n > 0.0, "第 {k} 格应有墨迹");
            let mx = sx / n;
            let my = sy / n;
            let expect_x = grid.x0 + *cx as f32 * grid.cell_w + grid.cell_w / 2.0;
            let expect_y = grid.y0 + *cy as f32 * grid.row_step + grid.cell_h / 2.0;
            assert!((mx - expect_x).abs() < grid.cell_w * 0.22, "第 {k} 格重心 x {mx} vs {expect_x}");
            assert!((my - expect_y).abs() < grid.cell_h * 0.3, "第 {k} 格重心 y {my} vs {expect_y}");
        }
    }

    #[test]
    fn grid_layout_wraps_by_columns() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 40.0,
            cell_h: 40.0,
            cols: 4,
            rows: 3,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(1);
        // 4 列 × 3 行 = 12 格，13 个字 → 第 13 个字留给下一页
        let text: String = "永".repeat(13);
        let res = layout_grid_text(&params, &font, &mut rng, &text, 0, 200, 200, &grid);
        assert_eq!(res.consumed, 12, "一页只放得下 12 格");
    }

    /// 一行刚好写满后紧跟换行符：换行只结束当前行，不应再额外跳一行。
    /// 旧实现先按"列满"换行、再把 `\n` 当普通换行处理，导致行号多加一次，
    /// 后面的字整体下移一行（甚至在页尾时整页丢字）。
    #[test]
    fn newline_after_exactly_full_row_does_not_skip_a_row() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 40.0,
            cell_h: 40.0,
            cols: 3,
            rows: 3,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(5);
        let res = layout_grid_text(&params, &font, &mut rng, "永国中\n一", 0, 160, 160, &grid);
        assert_eq!(res.consumed, 5, "换行后的「一」应在本页第二行第一格被消费");
        let ink = |x0: usize, y0: usize| -> usize {
            (y0..y0 + 40)
                .flat_map(|y| (x0..x0 + 40).map(move |x| y * 160 + x))
                .filter(|&idx| res.mask[idx])
                .count()
        };
        assert!(ink(0, 40) > 0, "第二行第一格应有「一」的墨迹");
        assert_eq!(ink(40, 40) + ink(80, 40), 0, "第二行其余格不应有墨迹");
        assert_eq!(ink(0, 80) + ink(40, 80) + ink(80, 80), 0, "第三行应整行为空");
    }

    /// 行满后先挤进一个收尾标点、再遇到换行符：同样只换一行，不能跳过下一行。
    #[test]
    fn newline_after_squeezed_punctuation_does_not_skip_a_row() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            end_chars: "，。".into(),
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 40.0,
            cell_h: 40.0,
            cols: 2,
            rows: 3,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(6);
        let res = layout_grid_text(&params, &font, &mut rng, "永国，\n一", 0, 160, 160, &grid);
        assert_eq!(res.consumed, 5, "挤进末格的标点 + 换行后，下一页首字应在本页第二行");
        let row_ink = |row: usize| -> usize {
            (row * 40..row * 40 + 40)
                .flat_map(|y| (0..160).map(move |x| y * 160 + x))
                .filter(|&idx| res.mask[idx])
                .count()
        };
        assert!(row_ink(1) > 0, "第二行第一格应有「一」的墨迹");
        assert_eq!(row_ink(2), 0, "第三行不应有墨迹（换行只应消耗一行）");
    }

    #[test]
    fn closing_punctuation_squeezes_into_last_cell_instead_of_new_row() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            end_chars: "，。".into(),
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 40.0,
            cell_h: 40.0,
            cols: 2,
            rows: 2,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(3);
        // 2 列：一/二 占满第一行，「，」应挤进 (0,1) 右半，三 换到第二行第一格
        let res = layout_grid_text(&params, &font, &mut rng, "一二，三", 0, 120, 120, &grid);
        assert_eq!(res.consumed, 4, "挤标点不占新格，四个字都应被消费");

        // (0,1) 的墨迹应偏向格子右半（正常居中的「二」+ 右移的「，」）
        let mut right_ink = 0usize;
        let mut left_ink = 0usize;
        for y in 0..40 {
            for x in 40..80 {
                if res.mask[y * 120 + x] {
                    if x >= 60 {
                        right_ink += 1;
                    } else {
                        left_ink += 1;
                    }
                }
            }
        }
        assert!(right_ink > 0, "末格右半应有标点墨迹");
        assert!(right_ink * 2 > left_ink, "标点应贴在末格右半（right={right_ink} left={left_ink}）");

        // 第二行第二格必须是空的：标点没有另起一行
        let second_row_second_cell: usize = (40..80)
            .flat_map(|y| (40..80).map(move |x| y * 120 + x))
            .filter(|&idx| res.mask[idx])
            .count();
        assert_eq!(second_row_second_cell, 0, "标点不应把「三」挤到第二格");
    }

    #[test]
    fn miswrite_rewrite_mode_terminates_and_consumes_all_text() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 26.0,
            font_size_sigma: 0.0,
            miswrite_rate: 1.0,
            miswrite_rewrite_mode: MiswriteMode::Rewrite,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 34.0,
            row_step: 34.0,
            cell_h: 34.0,
            cols: 3,
            rows: 3,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(11);
        // 9 格 + 每个错字多占一格 → 只排得下 4 个左右，但必须正常结束不卡死
        let res = layout_grid_text(&params, &font, &mut rng, "永国中一永国中一", 0, 200, 200, &grid);
        assert!(res.consumed > 0 && res.consumed <= 9, "consumed={}", res.consumed);
    }

    /// 漏掉一根竖线（折痕/褪色）时，格宽和列数必须仍然正确（按格线序号而不是根数）。
    #[test]
    fn missing_vertical_line_keeps_pitch_and_columns() {
        let mut img = essay_paper(620, 500, 50, 30);
        // 擦掉第 6 根竖线（x = 20 + 5*50 = 270）。
        let paper = image::Rgb([252, 252, 248]);
        for y in 0..img.height() {
            img.put_pixel(270, y, paper);
        }
        let det = detect_grid(&img).expect("漏一根竖线仍应识别出格子");
        assert!(
            (det.grid.cell_w - 50.0).abs() < 1.5,
            "漏线不应把格宽拉大：{}",
            det.grid.cell_w
        );
        assert_eq!(det.grid.cols, 11, "漏线不应少一列");
        assert!((det.grid.x0 - 20.0).abs() < 2.0, "起点 x {}", det.grid.x0);
        assert_eq!(det.vertical_lines, 11, "实际检测到的竖线根数（少 1 根）");
    }

    /// 横线间距明显不等距的手绘/表格线网格：均匀格距排不了，应拒绝而不是高置信度返回。
    #[test]
    fn uneven_horizontal_spacing_is_rejected() {
        let img_w = 620u32;
        let img_h = 460u32;
        let mut img = RgbImage::from_pixel(img_w, img_h, image::Rgb([252, 252, 248]));
        let line = image::Rgb([160, 60, 60]);
        // 竖线等距但贯穿整页，横线刻意不等距（50/60/70/60/80/60）。
        for c in 0..=10u32 {
            let x = 20 + c * 50;
            for y in 0..img_h {
                img.put_pixel(x, y, line);
            }
        }
        for y in [20u32, 70, 130, 200, 260, 340, 400] {
            for x in 20..=520 {
                img.put_pixel(x, y, line);
            }
        }
        assert!(
            detect_grid(&img).is_none(),
            "横向不等距的网格应判定识别失败（由用户手填/更换纸张）"
        );
    }

    /// 紧贴画布左上角（x0=y0=0）的数字稿纸：最小二乘截距可能是负的小数，
    /// 必须夹回 0，否则 one-click 识别成功后每次渲染都会因负坐标校验失败。
    #[test]
    fn edge_to_edge_grid_never_returns_negative_origin() {
        let (w, h) = (2480u32, 3508u32);
        let (cell, step, cols, rows) = (100u32, 140u32, 24u32, 25u32);
        let mut img = RgbImage::from_pixel(w, h, image::Rgb([252, 252, 248]));
        let line = image::Rgb([60, 60, 60]);
        for r in 0..rows {
            let top = r * step;
            for c in 0..=cols {
                let x = c * cell;
                for y in top..=top + cell {
                    img.put_pixel(x, y, line);
                }
            }
            for y in [top, top + cell] {
                for x in 0..=cols * cell {
                    img.put_pixel(x, y, line);
                }
            }
        }
        let det = detect_grid(&img).expect("满版方格纸应识别成功");
        assert!(
            det.grid.x0 >= 0.0 && det.grid.y0 >= 0.0,
            "拟合截距必须夹回非负：x0={} y0={}",
            det.grid.x0,
            det.grid.y0
        );
        assert!(det.grid.is_valid(), "识别结果必须能通过引擎校验：{:?}", det.grid);
        assert_eq!(det.grid.cols, cols, "列数");
        assert_eq!(det.grid.rows, rows, "行数");
    }

    /// 自动行数必须把最后一行格高算进去（旧公式少算一行）；显式 rows 超出画布时也要裁掉。
    #[test]
    fn auto_and_explicit_rows_are_clamped_to_canvas() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 26.0,
            font_size_sigma: 0.0,
            ..Default::default()
        };
        let mut rng = StdRng::seed_from_u64(13);

        // 画布高 210、行步进 80、格高 50：可放 3 行（顶边 0/80/160，第 3 行底 210）。
        let auto = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 80.0,
            cell_h: 50.0,
            cols: 2,
            rows: 0,
            center: true,
        };
        let text: String = "永".repeat(7);
        let res = layout_grid_text(&params, &font, &mut rng, &text, 0, 200, 210, &auto);
        assert_eq!(res.consumed, 6, "自动行数应能放满 3 行 × 2 列 = 6 字");

        // 显式 rows=10 但画布只放得下 2 行：只能消费 2×2=4 字，不能"消费了却画到画布外"。
        let explicit = GridLayout {
            rows: 10,
            cell_h: 40.0,
            row_step: 50.0,
            ..auto
        };
        let res = layout_grid_text(&params, &font, &mut rng, &text, 0, 200, 130, &explicit);
        assert_eq!(res.consumed, 4, "显式 rows 超出画布时应按实际可容纳行数裁剪");
    }

    /// CRLF 文本：`\r` 不占格，紧跟的 `\n` 只换一行。
    #[test]
    fn crlf_in_grid_text_does_not_add_blank_cells_or_rows() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 40.0,
            cell_h: 40.0,
            cols: 3,
            rows: 2,
            center: true,
        };
        let mut rng = StdRng::seed_from_u64(17);
        let res = layout_grid_text(&params, &font, &mut rng, "永国中\r\n一", 0, 160, 120, &grid);
        assert_eq!(res.consumed, 6, "\\r 与 \\n 都应被消费，且不额外占格");
        let row1_col0 = (40..80)
            .flat_map(|y| (0..40).map(move |x| y * 160 + x))
            .filter(|&idx| res.mask[idx])
            .count();
        assert!(row1_col0 > 0, "「一」应落在第二行第一格");
    }

    #[test]
    fn grid_paragraphs_wrap_start_new_rows_and_paginate() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            miswrite_rate: 0.0,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 50.0,
            cell_h: 40.0,
            cols: 2,
            rows: 2,
            center: true,
        };
        let paragraphs = vec![
            Paragraph {
                text: "永国中".into(),
                ..Default::default()
            },
            Paragraph {
                text: "一".into(),
                ..Default::default()
            },
        ];
        let mut rng = StdRng::seed_from_u64(3);
        let (w, h) = (160usize, 120usize);
        let pages = layout_grid_paragraphs_styled(
            &params,
            &font,
            None,
            &mut rng,
            &paragraphs,
            w,
            h,
            &grid,
        );
        assert_eq!(pages.len(), 2, "两段 4 个字在 2×2 格纸上应分两页");
        let m0 = pages[0].to_combined_mask(w, h);
        let ink = |mask: &[bool], col: usize, row: usize| -> usize {
            let x0 = col * 40;
            let y0 = row * 50;
            (y0..y0 + 40)
                .flat_map(|y| (x0..x0 + 40).map(move |x| y * w + x))
                .filter(|&idx| mask[idx])
                .count()
        };
        assert!(ink(&m0, 0, 0) > 0, "第一段首字应在第 1 行第 1 格");
        assert!(ink(&m0, 1, 0) > 0, "第一段第 2 字应折到第 1 行第 2 格");
        assert!(ink(&m0, 0, 1) > 0, "第一段第 3 字应折到第 2 行第 1 格");
        assert_eq!(ink(&m0, 1, 1), 0, "第 2 行第 2 格应为空");

        let m1 = pages[1].to_combined_mask(w, h);
        assert!(
            ink(&m1, 0, 0) > 0,
            "第二段应另起一行，并落在下一页首行第一格"
        );
        assert_eq!(ink(&m1, 1, 0), 0, "第二段只有一个字，第 2 格应为空");
    }

    #[test]
    fn grid_paragraphs_preserve_printed_layers() {
        let Some(font) = test_font() else {
            eprintln!("跳过：未找到 CJK 字体");
            return;
        };
        let params = HandwritingParams {
            font_size: 30.0,
            font_size_sigma: 0.0,
            perturb_x_sigma: 1.0,
            perturb_y_sigma: 1.0,
            perturb_theta_sigma: 0.05,
            ..Default::default()
        };
        let grid = GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 40.0,
            row_step: 50.0,
            cell_h: 40.0,
            cols: 2,
            rows: 2,
            center: true,
        };
        let paragraphs = vec![
            Paragraph {
                runs: vec![TextRun::new(
                    "永",
                    TextRunStyle {
                        printed: true,
                        ..Default::default()
                    },
                )],
                ..Default::default()
            },
            Paragraph {
                text: "国".into(),
                ..Default::default()
            },
        ];
        let mut rng = StdRng::seed_from_u64(4);
        let pages = layout_grid_paragraphs_styled(
            &params,
            &font,
            None,
            &mut rng,
            &paragraphs,
            160,
            120,
            &grid,
        );
        assert_eq!(pages.len(), 1);
        assert!(
            pages[0].layers.iter().any(|l| l.style.printed),
            "打印体 run 应保留独立打印层"
        );
        assert!(
            pages[0].layers.iter().any(|l| !l.style.printed),
            "手写段落应保留手写层"
        );
    }
}
