//! 把 PDF / DOCX 渲染成「打印预览」图片，用作手写底图，并自动识别标记的手写区域。
//!
//! 对应 Python 版 `core/doc_render.py`：
//! - PDF 用 pdfium 栅格化（`pdfium-render` 绑定；运行时需要 `pdfium.dll`，
//!   放在 exe 旁或系统 PATH 中。缺失时给出明确提示）
//! - DOCX 的忠实排版需要本机排版引擎：优先借助 Microsoft Word（COM 自动化，
//!   仅 Windows），其次 LibreOffice（`soffice --headless`），转成 PDF 后
//!   再走同一条栅格化链路。都没有时给出明确的安装提示。
//! - 自动区域检测：
//!   1. 图像高亮底色检测（Word 标准黄色/绿色/青色/粉色等高亮矩形区域）
//!   2. 文本占位符标签检测（`{{...}}` 与 `【...】`）
//!   3. 自动擦除原图上的高亮色块与占位文字为纯白底色，返回提取的 TextRegion 列表。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::core::docx_io::BodyElement;
use crate::core::docx_tables::{self, RectPx, TableView};
use crate::core::models::TextRegion;

/// 文档渲染错误。
#[derive(Debug, thiserror::Error)]
pub enum DocRenderError {
    #[error("不支持的文档类型：{0}（支持 .pdf / .docx）")]
    UnsupportedExtension(String),
    #[error("PDF 没有可渲染的页面：{0}")]
    NoPages(String),
    #[error(
        "无法把 DOCX 转成打印预览：需要本机安装 Microsoft Word 或 LibreOffice。\n\
         也可以先在 Word 里把文档另存为 PDF，再直接导入 PDF。"
    )]
    DocxConversionUnavailable,
    #[error("pdfium 加载失败：{0}（请把 pdfium.dll 放到程序目录，或安装后加入 PATH）")]
    PdfiumUnavailable(String),
    #[error("{0}")]
    Other(String),
}

impl From<std::io::Error> for DocRenderError {
    fn from(e: std::io::Error) -> Self {
        DocRenderError::Other(e.to_string())
    }
}

/// 像素包围盒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundingBox {
    pub min_x: u32,
    pub min_y: u32,
    pub max_x: u32,
    pub max_y: u32,
    pub highlight: Option<String>,
}

impl BoundingBox {
    pub fn new(min_x: u32, min_y: u32, max_x: u32, max_y: u32) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
            highlight: None,
        }
    }

    pub fn with_highlight(min_x: u32, min_y: u32, max_x: u32, max_y: u32, highlight: impl Into<String>) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
            highlight: Some(highlight.into()),
        }
    }

    pub fn width(&self) -> u32 {
        self.max_x.saturating_sub(self.min_x) + 1
    }

    pub fn height(&self) -> u32 {
        self.max_y.saturating_sub(self.min_y) + 1
    }

    pub fn union(&self, other: &BoundingBox) -> BoundingBox {
        BoundingBox {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
            highlight: self.highlight.clone().or_else(|| other.highlight.clone()),
        }
    }

    pub fn intersects(&self, other: &BoundingBox) -> bool {
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }
}

/// 将 RGB 高亮颜色分类为标准颜色名称（如 "yellow", "green", "cyan", "magenta", "pink", "red", "blue" 等）。
pub fn classify_highlight_color(r: u8, g: u8, b: u8) -> &'static str {
    let (rf, gf, bf) = (r as f32, g as f32, b as f32);
    if rf > 160.0 && gf > 160.0 && bf < 140.0 {
        "yellow"
    } else if gf > 150.0 && bf > 150.0 && rf < 150.0 {
        "cyan"
    } else if rf > 180.0 && bf > 140.0 && gf < 170.0 {
        if gf < 100.0 && bf > 180.0 {
            "magenta"
        } else {
            "pink"
        }
    } else if gf > rf && gf > bf {
        "green"
    } else if bf > rf && bf > gf {
        if gf > 140.0 {
            "cyan"
        } else {
            "blue"
        }
    } else if rf > gf && rf > bf {
        if bf > 100.0 {
            "pink"
        } else {
            "red"
        }
    } else {
        "yellow"
    }
}

/// 判断像素是否属于高亮底色（如 Word 标准黄色、绿色、青色、品红、粉红、蓝色、红色等浅色/高饱和度底色）。
pub fn is_highlight_pixel(r: u8, g: u8, b: u8) -> bool {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let diff = max - min;
    // 灰度差必须足够大（排除黑白灰背景及文字抗锯齿）
    if diff < 30 {
        return false;
    }
    // 亮度必须足够（高亮是浅色底色，排除深色文字）
    if max < 90 {
        return false;
    }
    // 饱和度 diff / max >= 0.20
    let sat = diff as f32 / max as f32;
    sat >= 0.20
}

/// 检测图像中的高亮区域包围盒。
pub fn detect_highlight_boxes(img: &image::RgbImage) -> Vec<BoundingBox> {
    let width = img.width();
    let height = img.height();
    if width == 0 || height == 0 {
        return Vec::new();
    }

    let mut visited = vec![false; (width * height) as usize];
    let mut raw_boxes = Vec::new();

    // 8-邻域连通性
    let dx = [-1, 0, 1, -1, 1, -1, 0, 1];
    let dy = [-1, -1, -1, 0, 0, 1, 1, 1];

    let mut queue = Vec::new();

    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) as usize;
            if visited[idx] {
                continue;
            }
            let pixel = img.get_pixel(x, y);
            if !is_highlight_pixel(pixel[0], pixel[1], pixel[2]) {
                continue;
            }

            // BFS 收集连通块
            visited[idx] = true;
            queue.clear();
            queue.push((x, y));

            let mut min_x = x;
            let mut max_x = x;
            let mut min_y = y;
            let mut max_y = y;
            let mut count = 0usize;
            let mut sum_r: u64 = pixel[0] as u64;
            let mut sum_g: u64 = pixel[1] as u64;
            let mut sum_b: u64 = pixel[2] as u64;

            let mut head = 0;
            while head < queue.len() {
                let (cx, cy) = queue[head];
                head += 1;
                count += 1;

                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                for dir in 0..8 {
                    let nx = cx as i32 + dx[dir];
                    let ny = cy as i32 + dy[dir];
                    if nx >= 0 && nx < width as i32 && ny >= 0 && ny < height as i32 {
                        let n_idx = (ny as u32 * width + nx as u32) as usize;
                        if !visited[n_idx] {
                            let np = img.get_pixel(nx as u32, ny as u32);
                            if is_highlight_pixel(np[0], np[1], np[2]) {
                                visited[n_idx] = true;
                                queue.push((nx as u32, ny as u32));
                                sum_r += np[0] as u64;
                                sum_g += np[1] as u64;
                                sum_b += np[2] as u64;
                            }
                        }
                    }
                }
            }

            let bw = max_x - min_x + 1;
            let bh = max_y - min_y + 1;

            // 过滤噪声：最小宽度 >= 15，最小高度 >= 8，像素数 >= 30
            if bw >= 15 && bh >= 8 && count >= 30 {
                let avg_r = (sum_r / count as u64) as u8;
                let avg_g = (sum_g / count as u64) as u8;
                let avg_b = (sum_b / count as u64) as u8;
                let color_name = classify_highlight_color(avg_r, avg_g, avg_b);
                raw_boxes.push(BoundingBox {
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                    highlight: Some(color_name.to_string()),
                });
            }
        }
    }

    merge_close_boxes(raw_boxes)
}

fn should_merge_boxes(a: &BoundingBox, b: &BoundingBox) -> bool {
    // 0. 高亮颜色不同不合并
    if a.highlight != b.highlight {
        return false;
    }

    // 1. 直接相交或包含
    if a.intersects(b) {
        return true;
    }

    // 2. 同行相邻且水平间隙较小 (gap <= 20 像素，垂直重叠超过较小高度的 40%)
    let overlap_y = (a.max_y.min(b.max_y) as i32) - (a.min_y.max(b.min_y) as i32) + 1;
    let min_h = a.height().min(b.height()) as i32;
    if overlap_y > 0 && overlap_y >= (min_h * 2 / 5) {
        let gap_x = if a.max_x < b.min_x {
            b.min_x - a.max_x
        } else {
            a.min_x.saturating_sub(b.max_x)
        };
        if gap_x <= 20 {
            return true;
        }
    }

    // 3. 多行段落垂直连续段 (同色，水平重叠 >= 40% 较小宽度，垂直间隙 gap_y <= min_h * 3 / 2)
    //    注意用两框中较小的高度（行框高度）做基准：合并是迭代进行的，current 已是
    //    增长后的累计大框，若按 max_h 计算阈值，串起来的框会吞并下方任意远的内容
    //    （包括两段高亮之间未高亮的标题行）。
    let overlap_x = (a.max_x.min(b.max_x) as i32) - (a.min_x.max(b.min_x) as i32) + 1;
    let min_w = a.width().min(b.width()) as i32;
    if overlap_x > 0 && overlap_x >= (min_w * 2 / 5) {
        let gap_y = if a.max_y < b.min_y {
            b.min_y - a.max_y
        } else {
            a.min_y.saturating_sub(b.max_y)
        };
        let min_h = a.height().min(b.height()) as i32;
        if (gap_y as i32) <= (min_h * 3 / 2) {
            return true;
        }
    }

    false
}

/// 合并相邻或重叠的高亮矩形框。
pub fn merge_close_boxes(mut boxes: Vec<BoundingBox>) -> Vec<BoundingBox> {
    if boxes.len() <= 1 {
        return boxes;
    }

    let mut changed = true;
    while changed {
        changed = false;
        let mut next = Vec::new();
        let mut merged = vec![false; boxes.len()];

        for i in 0..boxes.len() {
            if merged[i] {
                continue;
            }
            let mut current = boxes[i].clone();
            for j in (i + 1)..boxes.len() {
                if merged[j] {
                    continue;
                }
                if should_merge_boxes(&current, &boxes[j]) {
                    current = current.union(&boxes[j]);
                    merged[j] = true;
                    changed = true;
                }
            }
            next.push(current);
        }
        boxes = next;
    }

    boxes
}

/// 换行签名合并：同一句高亮跨行折断时，行尾条纹与下一行行首条纹水平投影零重叠，
/// 规则 3 的 40% 重叠要求判不合并 → 一句话被上下切成两个区域。此函数按换行签名
/// 「上行条纹是行尾（同行右侧无字符）& 下行条纹是行首（同行左侧无字符）& 同色 &
/// 垂直间隙 ≤ 1.5×较小框高」把这类条纹对合并回来；在 merge_close_boxes 之后调用，
/// 只处理其漏网的零重叠跨行对。签名用行内字符占位而非页面版心边：对离群字符
/// 坐标（如 loose bounds 越界）免疫。
///
/// 只对「原始条纹对」做单趟配对，合并结果不再参与后续配对：多行句子（3 条纹
/// 以上）的水平重叠行已被规则 3 提前串起，到达这里的基本是 2 条纹短句；若允许
/// 联合框继续配对，其高度会让间隙阈值（1.5×较小框高）失真，把上方无关段落
/// 整块吞进来（实测复现过），故显式禁止链式合并。
pub fn merge_wrap_line_boxes(
    boxes: Vec<BoundingBox>,
    chars: &[ExtractedChar],
) -> Vec<BoundingBox> {
    // 无字符流时行尾/行首判定空真，会退化成"同色+垂直邻近即合并"，直接不合并
    if boxes.len() <= 1 || chars.is_empty() {
        return boxes;
    }

    let mut result: Vec<BoundingBox> = Vec::new();
    let mut consumed = vec![false; boxes.len()];
    for i in 0..boxes.len() {
        if consumed[i] {
            continue;
        }
        // 判定始终用原始框 i 与原始框 j：union 后的 current 只作输出；
        // 发射或被吸收的框都标记 consumed，防止后续框再与它配对造成重复合并
        let mut current = boxes[i].clone();
        for j in (i + 1)..boxes.len() {
            if consumed[j] {
                continue;
            }
            if is_wrap_pair(&boxes[i], &boxes[j], chars) {
                current = current.union(&boxes[j]);
                consumed[j] = true;
            }
        }
        consumed[i] = true;
        result.push(current);
    }
    result
}

/// 判断 b 是否是 a 的跨行延续（换行签名：上行条纹为行尾、下行条纹为行首）。
/// 上下关系按 min_y 归一，输入顺序无关；垂直阈值沿用规则 3 的行距容差
/// （间隙 ≤ 1.5×较小框高），行尾/行首容差为半个较小框高（可吸收行尾空格）。
fn is_wrap_pair(a: &BoundingBox, b: &BoundingBox, chars: &[ExtractedChar]) -> bool {
    if a.highlight != b.highlight {
        return false;
    }
    let (upper, lower) = if a.min_y <= b.min_y { (a, b) } else { (b, a) };
    // 必须严格换行到下一行（同一行内的左右分块不归换行签名管）
    if lower.min_y <= upper.min_y {
        return false;
    }
    let min_h = upper.height().min(lower.height()) as i32;
    let gap_y = lower.min_y as i32 - upper.max_y as i32;
    if gap_y > (min_h * 3 / 2) {
        return false;
    }
    let tol = min_h as f32 / 2.0;

    // 行尾：与上行条纹同行的字符中，没有谁整个落在条纹右侧（超出容差）。
    // 行带判定要求重叠 ≥ 字高一半：相邻行条纹常在边界相触（1px 重叠），
    // 不收紧会把下一行的字符误算进上一行
    let in_band = |c: &ExtractedChar, b: &BoundingBox| {
        let overlap = c.max_y.min(b.max_y as f32) - c.min_y.max(b.min_y as f32);
        overlap > 0.0 && overlap >= (c.max_y - c.min_y) * 0.5
    };
    let upper_right = upper.max_x as f32 + tol;
    let chars_right_of_upper = chars
        .iter()
        .any(|c| in_band(c, upper) && c.min_x > upper_right);
    if chars_right_of_upper {
        return false;
    }

    // 行首：与下行条纹同行的字符中，没有谁整个落在条纹左侧（超出容差）
    let lower_left = lower.min_x as f32 - tol;
    let chars_left_of_lower = chars
        .iter()
        .any(|c| in_band(c, lower) && c.max_x < lower_left);
    !chars_left_of_lower
}

/// 在图像上将高亮矩形区域及残留的高亮像素抹白为纯白 `#FFFFFF`。
pub fn erase_highlight_boxes(img: &mut image::RgbImage, boxes: &[BoundingBox]) {
    let width = img.width();
    let height = img.height();

    // 1. 将检测到的包围盒矩形内全部置为纯白
    for b in boxes {
        let x0 = b.min_x.min(width.saturating_sub(1));
        let x1 = b.max_x.min(width.saturating_sub(1));
        let y0 = b.min_y.min(height.saturating_sub(1));
        let y1 = b.max_y.min(height.saturating_sub(1));

        for y in y0..=y1 {
            for x in x0..=x1 {
                img.put_pixel(x, y, image::Rgb([255, 255, 255]));
            }
        }
    }

    // 2. 将整页中任何残留的高亮颜色像素也置为纯白（消除边缘溢色）
    for y in 0..height {
        for x in 0..width {
            let p = img.get_pixel(x, y);
            if is_highlight_pixel(p[0], p[1], p[2]) {
                img.put_pixel(x, y, image::Rgb([255, 255, 255]));
            }
        }
    }
}

/// 按字符包围盒擦白（glyph 级擦除：只清字形矩形，保留穿过区域的表格线）。
///
/// 纵向用紧包围盒（[`ExtractedChar::ink_v_span`]），缺失时回退 loose；且按像素
/// 覆盖取整、不再外扩：pdfium 的 loose 纵向是「行高」，表格行高紧贴边框时会
/// 上下各压住一条线；即使 tight，字底距边框也可能只有 1–2px，再 +pad 仍会擦出
/// 缺口。横向仍用 loose + pad（≈字前进宽度），保证左右抗锯齿清干净。
pub(crate) fn erase_char_boxes(
    img: &mut image::RgbImage,
    chars: &[ExtractedChar],
    idxs: &[usize],
    pad: i32,
) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    for &i in idxs {
        let c = match chars.get(i) {
            Some(c) => c,
            None => continue,
        };
        let x0 = (c.min_x.floor() as i32 - pad).max(0);
        let x1 = ((c.max_x.ceil() as i32) + pad).min(w - 1);
        let (ink_y0, ink_y1) = c.ink_v_span();
        // 纵向不外扩：按像素覆盖取整到紧包围盒内部。行高极紧的真实表格里
        // 字底距边框可能只有 1.6px，再 +2 抗锯齿余量会把边框擦出缺口；
        // tight 本身已覆盖字形像素，floor(min)..ceil(max)-1 足够清字。
        let y0 = (ink_y0.floor() as i32).max(0);
        let y1 = ((ink_y1.ceil() as i32) - 1).min(h - 1);
        if x1 < x0 || y1 < y0 {
            continue;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                img.put_pixel(x as u32, y as u32, image::Rgb([255, 255, 255]));
            }
        }
    }
}

/// 按字符包围盒擦白，但纵向额外钳制在 `clamp_y`（像素区间，右端开）内。
///
/// 只给 tight 缺失（[`ExtractedChar::ink_v_span`] 会回退 loose）的畸形字形用：
/// 异常字体矩阵可能把 loose 纵向撑到整页（如 0..300），按 loose 逐字形擦会拉出
/// 一条全高白带、把表格线切断。钳到标签中位数过滤后的区域矩形即可；横向与取整
/// 口径和 [`erase_char_boxes`] 完全一致，钳位后为空则跳过。
fn erase_char_boxes_clamped_y(
    img: &mut image::RgbImage,
    chars: &[ExtractedChar],
    idxs: &[usize],
    pad: i32,
    clamp_y: (f32, f32),
) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    // 右端开区间：clamp_y.1 是「不擦」的第一行，故 ceil-1 才是最后一行
    let clamp_y0 = clamp_y.0.floor() as i32;
    let clamp_y1 = (clamp_y.1.ceil() as i32) - 1;
    for &i in idxs {
        let c = match chars.get(i) {
            Some(c) => c,
            None => continue,
        };
        let x0 = (c.min_x.floor() as i32 - pad).max(0);
        let x1 = ((c.max_x.ceil() as i32) + pad).min(w - 1);
        let (ink_y0, ink_y1) = c.ink_v_span();
        let y0 = (ink_y0.floor() as i32).max(clamp_y0).max(0);
        let y1 = ((ink_y1.ceil() as i32) - 1).min(clamp_y1).min(h - 1);
        if x1 < x0 || y1 < y0 {
            continue;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                img.put_pixel(x as u32, y as u32, image::Rgb([255, 255, 255]));
            }
        }
    }
}

/// BoundingBox 是否完整落在 RectPx 内（2px 容差，容纳包围盒贴合误差）。
fn rect_contains_box(r: &crate::core::docx_tables::RectPx, b: &BoundingBox) -> bool {
    let rx1 = r.x + r.w;
    let ry1 = r.y + r.h;
    b.min_x as i32 >= r.x - 2
        && b.max_x as i32 <= rx1 + 2
        && b.min_y as i32 >= r.y - 2
        && b.max_y as i32 <= ry1 + 2
}

/// 匹配到的文本标签结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagMatch {
    pub start_char_idx: usize,
    pub end_char_idx: usize,
    pub inner_text: String,
}

/// 在字符流中扫描 `{{...}}` 或 `【...】` 占位标签。
pub fn scan_text_tags(chars: &[char]) -> Vec<TagMatch> {
    let mut matches = Vec::new();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        // 匹配 {{...}}
        if i + 1 < len && chars[i] == '{' && chars[i + 1] == '{' {
            let mut j = i + 2;
            let mut found = false;
            while j + 1 < len {
                if chars[j] == '}' && chars[j + 1] == '}' {
                    let inner: String = chars[(i + 2)..j].iter().collect();
                    matches.push(TagMatch {
                        start_char_idx: i,
                        end_char_idx: j + 1,
                        inner_text: inner.trim().to_string(),
                    });
                    i = j + 2;
                    found = true;
                    break;
                } else if (chars[j] == '{' && chars[j + 1] == '{') || chars[j] == '\n' || chars[j] == '\r' {
                    i = j;
                    found = true;
                    break;
                }
                j += 1;
            }
            if !found {
                i += 1;
            }
        }
        // 匹配 【...】
        else if chars[i] == '【' {
            let mut j = i + 1;
            let mut found = false;
            while j < len {
                if chars[j] == '】' {
                    let inner: String = chars[(i + 1)..j].iter().collect();
                    matches.push(TagMatch {
                        start_char_idx: i,
                        end_char_idx: j,
                        inner_text: inner.trim().to_string(),
                    });
                    i = j + 1;
                    found = true;
                    break;
                } else if chars[j] == '【' || chars[j] == '\n' || chars[j] == '\r' {
                    i = j;
                    found = true;
                    break;
                }
                j += 1;
            }
            if !found {
                i += 1;
            }
        } else {
            i += 1;
        }
    }

    matches
}

/// 页面级标签扫描：PDF 文本层可能在标签内部插入零尺寸的 `\r`/`\n`
///（同一视觉行里相邻 run 的边界），直接 `scan_text_tags` 会把它当成换行、
/// 放弃匹配，导致 `{{打印:}}` 前缀残留在底图上。这里先剔除零尺寸控制符，
/// 再用匹配字符的纵向跨度拒绝真正跨行的标签（避免整框擦到两行之间的
/// 表格线）。
fn scan_text_tags_on_page(page_chars: &[ExtractedChar]) -> Vec<TagMatch> {
    let mut idxs = Vec::with_capacity(page_chars.len());
    let mut chars = Vec::with_capacity(page_chars.len());
    for (i, c) in page_chars.iter().enumerate() {
        if c.ch.is_control() && c.max_x <= c.min_x && c.max_y <= c.min_y {
            continue;
        }
        idxs.push(i);
        chars.push(c.ch);
    }

    let mut out = Vec::new();
    for m in scan_text_tags(&chars) {
        let mut spans: Vec<(f32, f32)> = Vec::new();
        for &i in &idxs[m.start_char_idx..=m.end_char_idx] {
            let (a, b) = page_chars[i].ink_v_span();
            if b > a {
                spans.push((a, b));
            }
        }
        if spans.is_empty() {
            continue;
        }
        let mut heights: Vec<f32> = spans.iter().map(|(a, b)| b - a).collect();
        heights.sort_by(f32::total_cmp);
        let median_h = heights.get(heights.len() / 2).copied().unwrap_or(0.0);
        let usable: Vec<(f32, f32)> = spans
            .iter()
            .copied()
            .filter(|(a, b)| median_h <= 0.0 || (b - a) <= median_h * 2.0)
            .collect();
        let usable = if usable.is_empty() { spans } else { usable };
        let lo = usable.iter().map(|&(a, _)| a).fold(f32::INFINITY, f32::min);
        let hi = usable.iter().map(|&(_, b)| b).fold(f32::NEG_INFINITY, f32::max);
        // 单行标签的纵向跨度 ≈ 字高；真正跨行的标签至少多出半个行距。
        if hi - lo > median_h * 1.6 + 6.0 {
            continue;
        }
        out.push(TagMatch {
            start_char_idx: idxs[m.start_char_idx],
            end_char_idx: idxs[m.end_char_idx],
            inner_text: m.inner_text,
        });
    }
    out
}

/// PDF 提取的单个字符对象及其在页面像素空间的位置与字号。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedChar {
    pub ch: char,
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
    pub font_size_pt: f32,
    /// 紧包围盒（tight bounds）的字符高度（点）。全角字符的紧包围盒高 ≈ 字号，
    /// 用于校准 scaled_font_size 对嵌入字体矩阵的偏差（如 Word 中文 PDF 返回
    /// 值偏大 ~6%，会让原文恰好占满行宽的文本在区域内放不下而整行折行）。
    pub glyph_h_pt: f32,
    /// 紧包围盒的像素纵向范围（原点左上）。0 表示未提供，擦除/锚定时回退 loose。
    ///
    /// pdfium 的 loose 纵向范围是「行高」：LibreOffice 等渲染器导出的表格 PDF 里
    /// 行高可能紧贴表格线，按 loose 擦字会把边框擦出缺口；按 loose 生成区域又会
    /// 让手写整体上移。tight 才是字形本身的纵向范围。
    pub tight_min_y: f32,
    pub tight_max_y: f32,
}

impl ExtractedChar {
    /// 擦除/区域纵向锚定用的范围：优先紧包围盒，缺失（0 高）时回退 loose。
    pub(crate) fn ink_v_span(&self) -> (f32, f32) {
        if self.tight_max_y > self.tight_min_y {
            (self.tight_min_y, self.tight_max_y)
        } else {
            (self.min_y, self.max_y)
        }
    }
}

/// 是否为全角（CJK 表意文字 / 假名 / 谚文）字符：其紧包围盒高度 ≈ 字号，
/// 可用于字号校准。标点与西文不包括在内（紧包围盒远小于字号）。
fn is_full_width_char(ch: char) -> bool {
    let c = ch as u32;
    // CJK 统一表意文字及扩展 A / B..
    (0x3400..=0x4DBF).contains(&c)
        || (0x4E00..=0x9FFF).contains(&c)
        || (0x20000..=0x2FA1F).contains(&c)
        // CJK 兼容表意文字
        || (0xF900..=0xFAFF).contains(&c)
        // 平假名 / 片假名
        || (0x3041..=0x30FF).contains(&c)
        // 谚文音节
        || (0xAC00..=0xD7A3).contains(&c)
}

/// 从匹配字符解析字号（像素）。
///
/// `scaled_font_size` 对嵌入非标准 FontMatrix 的字体（如 Word 导出的中文
/// PDF）会整体偏大约 5%~10%；存在全角字符时用其紧包围盒高度（≈字号的
/// 0.95~0.97 倍）做上限校准，取二者较小值——宁可略小也不放不下。
fn resolve_font_size_px(chars: &[&ExtractedChar], avg_scaled_pt: f32, scale: f32) -> i32 {
    let scaled_px = if avg_scaled_pt > 0.0 {
        (avg_scaled_pt * scale).round() as i32
    } else {
        0
    };
    let fw_glyphs: Vec<f32> = chars
        .iter()
        .filter(|c| is_full_width_char(c.ch) && c.glyph_h_pt > 0.0)
        .map(|c| c.glyph_h_pt)
        .collect();
    if !fw_glyphs.is_empty() {
        // 取最大值避免标点/小字形拉低
        let glyph_px = (fw_glyphs.iter().cloned().fold(0.0_f32, f32::max) * scale).round() as i32;
        if scaled_px > 0 {
            return scaled_px.min(glyph_px);
        }
        return glyph_px;
    }
    scaled_px
}

/// 清理提取文本中可能包含的模板标签语法（如 `{{...}}`、`【...】`、`{{手写:...}}` 等）。
pub fn strip_tag_syntax(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // 1. 如果整体被 {{ ... }} 包裹
    if let Some(inner) = trimmed.strip_prefix("{{").and_then(|s| s.strip_suffix("}}")) {
        let inner = inner.trim();
        if let Some(pos) = inner.find(':').or_else(|| inner.find('：')) {
            let colon_len = if inner.as_bytes()[pos] == b':' { 1 } else { '：'.len_utf8() };
            return inner[pos + colon_len..].trim().to_string();
        }
        return inner.to_string();
    }

    // 2. 如果整体被 【 ... 】 包裹
    if let Some(inner) = trimmed.strip_prefix('【').and_then(|s| s.strip_suffix('】')) {
        let inner = inner.trim();
        if let Some(pos) = inner.find(':').or_else(|| inner.find('：')) {
            let colon_len = if inner.as_bytes()[pos] == b':' { 1 } else { '：'.len_utf8() };
            return inner[pos + colon_len..].trim().to_string();
        }
        return inner.to_string();
    }

    // 3. 扫描并替换内部可能存在的内联标签
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut result = String::new();
    let mut i = 0;
    let mut replaced_tag = false;

    while i < len {
        if i + 1 < len && chars[i] == '{' && chars[i + 1] == '{' {
            let mut j = i + 2;
            let mut found = false;
            while j + 1 < len {
                if chars[j] == '}' && chars[j + 1] == '}' {
                    let inner: String = chars[(i + 2)..j].iter().collect();
                    let inner_str = inner.trim();
                    let body = if let Some(pos) = inner_str.find(':').or_else(|| inner_str.find('：')) {
                        let colon_len = if inner_str.as_bytes()[pos] == b':' { 1 } else { '：'.len_utf8() };
                        inner_str[pos + colon_len..].trim()
                    } else {
                        inner_str
                    };
                    result.push_str(body);
                    i = j + 2;
                    found = true;
                    replaced_tag = true;
                    break;
                }
                j += 1;
            }
            if !found {
                result.push(chars[i]);
                i += 1;
            }
        } else if chars[i] == '【' {
            let mut j = i + 1;
            let mut found = false;
            while j < len {
                if chars[j] == '】' {
                    let inner: String = chars[(i + 1)..j].iter().collect();
                    let inner_str = inner.trim();
                    let body = if let Some(pos) = inner_str.find(':').or_else(|| inner_str.find('：')) {
                        let colon_len = if inner_str.as_bytes()[pos] == b':' { 1 } else { '：'.len_utf8() };
                        inner_str[pos + colon_len..].trim()
                    } else {
                        inner_str
                    };
                    result.push_str(body);
                    i = j + 1;
                    found = true;
                    replaced_tag = true;
                    break;
                }
                j += 1;
            }
            if !found {
                result.push(chars[i]);
                i += 1;
            }
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }

    if replaced_tag {
        result.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// 从 PDF 页面提取所有文字字符及其包围盒（像素坐标）与字号。
pub fn extract_pdf_page_chars(
    page: &pdfium_render::prelude::PdfPage,
    dpi: u32,
) -> Vec<ExtractedChar> {
    let text_page = match page.text() {
        Ok(tp) => tp,
        Err(_) => return Vec::new(),
    };

    let scale = dpi as f32 / 72.0;
    let page_height_pt = page.height().value;
    let mut chars = Vec::new();

    for char_obj in text_page.chars().iter() {
        if let Some(ch) = char_obj.unicode_char() {
            if ch == '\0' {
                continue;
            }
            let (left, right, bottom, top) = if let Ok(rect) =
                char_obj.loose_bounds().or_else(|_| char_obj.tight_bounds())
            {
                (
                    rect.left().value,
                    rect.right().value,
                    rect.bottom().value,
                    rect.top().value,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };

            let font_size_pt = {
                let sz = char_obj.scaled_font_size().value;
                if sz > 0.0 && !sz.is_nan() {
                    sz
                } else {
                    (top - bottom).abs()
                }
            };
            let tight = char_obj.tight_bounds().ok();
            let glyph_h_pt = tight
                .as_ref()
                .map(|r| (r.top().value - r.bottom().value).abs())
                .unwrap_or(0.0);

            let min_x = (left * scale).min(right * scale);
            let max_x = (left * scale).max(right * scale);
            let py1 = (page_height_pt - top) * scale;
            let py2 = (page_height_pt - bottom) * scale;
            let min_y = py1.min(py2);
            let max_y = py1.max(py2);
            // 紧包围盒像素纵向范围：与 loose 同口径换算，供擦字/区域锚定使用。
            // tight 取不到时留 0，ink_v_span() 自动回退 loose。
            let (tight_min_y, tight_max_y) = match tight.as_ref() {
                Some(r) => {
                    let t1 = (page_height_pt - r.top().value) * scale;
                    let t2 = (page_height_pt - r.bottom().value) * scale;
                    (t1.min(t2), t1.max(t2))
                }
                None => (0.0, 0.0),
            };

            chars.push(ExtractedChar {
                ch,
                min_x,
                min_y,
                max_x,
                max_y,
                font_size_pt,
                glyph_h_pt,
                tight_min_y,
                tight_max_y,
            });
        }
    }

    chars
}

/// 从字符列表中提取落在高亮包围盒内的文字与字号、行距、缩进。
/// - 自动过滤掉不在包围盒内的字符（带 4 像素容差）；
/// - 按阅读顺序分行排序（行内从左到右，行间从上到下）；
/// - 清理占位标签语法（如 `{{...}}`、`【...】`、`{{手写:...}}` 等）；
/// - 计算匹配字符的平均字号（像素）、行距与首行缩进。
pub fn extract_text_and_font_size_for_box(
    chars: &[ExtractedChar],
    b: &BoundingBox,
    scale: f32,
) -> (String, i32, f32, f32) {
    if chars.is_empty() {
        return (String::new(), 0, 0.0, 0.0);
    }

    let pad = 4.0f32;
    let box_min_x = (b.min_x as f32 - pad).max(0.0);
    let box_max_x = b.max_x as f32 + pad;
    let box_min_y = (b.min_y as f32 - pad).max(0.0);
    let box_max_y = b.max_y as f32 + pad;

    let mut matched: Vec<&ExtractedChar> = Vec::new();

    for c in chars {
        if c.ch.is_control() && c.ch != '\n' && c.ch != '\t' {
            continue;
        }

        let cx = (c.min_x + c.max_x) / 2.0;
        let cy = (c.min_y + c.max_y) / 2.0;

        let center_inside =
            cx >= box_min_x && cx <= box_max_x && cy >= box_min_y && cy <= box_max_y;

        let overlap_x = (c.max_x.min(box_max_x) - c.min_x.max(box_min_x)).max(0.0);
        let overlap_y = (c.max_y.min(box_max_y) - c.min_y.max(box_min_y)).max(0.0);
        let char_w = (c.max_x - c.min_x).abs().max(1.0);
        let char_h = (c.max_y - c.min_y).abs().max(1.0);
        let overlap_area = overlap_x * overlap_y;
        let char_area = char_w * char_h;
        let overlap_inside = overlap_area >= 0.3 * char_area;

        if center_inside || overlap_inside {
            matched.push(c);
        }
    }

    if matched.is_empty() {
        return (String::new(), 0, 0.0, 0.0);
    }

    // 计算平均字号 (pt -> px)：全角字符存在时用紧包围盒高度校准（见 resolve_font_size_px）
    let valid_font_sizes: Vec<f32> = matched
        .iter()
        .map(|c| c.font_size_pt)
        .filter(|&s| s > 0.0 && !s.is_nan())
        .collect();

    let avg_font_size_pt = if !valid_font_sizes.is_empty() {
        valid_font_sizes.iter().sum::<f32>() / valid_font_sizes.len() as f32
    } else {
        0.0
    };

    let avg_char_h = matched
        .iter()
        .map(|c| (c.max_y - c.min_y).abs())
        .filter(|&h| h > 0.0)
        .sum::<f32>()
        / matched.len().max(1) as f32;

    let font_size_px = {
        let resolved = resolve_font_size_px(&matched, avg_font_size_pt, scale);
        if resolved > 0 {
            resolved
        } else if avg_char_h > 2.0 {
            avg_char_h.round() as i32
        } else {
            (b.height() as f32 * 0.8).round().max(1.0) as i32
        }
    };

    // 按阅读顺序排序：先按垂直中心坐标粗排
    matched.sort_by(|a, b| {
        let ay = (a.min_y + a.max_y) / 2.0;
        let by = (b.min_y + b.max_y) / 2.0;
        ay.total_cmp(&by).then_with(|| a.min_x.total_cmp(&b.min_x))
    });

    // 动态分行
    let line_threshold = if font_size_px > 0 {
        (font_size_px as f32 * 0.5).max(4.0)
    } else if avg_char_h > 0.0 {
        (avg_char_h * 0.5).max(4.0)
    } else {
        (b.height() as f32 * 0.5).max(4.0)
    };

    let mut lines: Vec<Vec<&ExtractedChar>> = Vec::new();
    for c in matched {
        let cy = (c.min_y + c.max_y) / 2.0;
        if let Some(last_line) = lines.last_mut() {
            let line_avg_cy = last_line
                .iter()
                .map(|ch| (ch.min_y + ch.max_y) / 2.0)
                .sum::<f32>()
                / last_line.len() as f32;
            if (cy - line_avg_cy).abs() <= line_threshold {
                last_line.push(c);
                continue;
            }
        }
        lines.push(vec![c]);
    }

    // 各行内按 x 坐标升序排序
    for line in &mut lines {
        line.sort_by(|a, b| {
            a.min_x
                .total_cmp(&b.min_x)
                .then_with(|| a.min_y.total_cmp(&b.min_y))
        });
    }

    // 行距与首行缩进检测前，先按行收集（行内去首尾空白：PDF 文本层的行尾空格
    // 会与排版换行叠加产生空行槽，把后续行整体推低一行）
    let mut trimmed_lines: Vec<Vec<&ExtractedChar>> = Vec::new();
    for line in &lines {
        let mut l = line.clone();
        while l.last().map(|c| c.ch == ' ').unwrap_or(false) {
            l.pop();
        }
        while l.first().map(|c| c.ch == ' ').unwrap_or(false) {
            l.remove(0);
        }
        if !l.is_empty() {
            trimmed_lines.push(l);
        }
    }

    // 行距与首行缩进检测
    let mut detected_line_spacing = 0.0f32;
    if lines.len() >= 2 {
        let line_centers: Vec<f32> = lines
            .iter()
            .map(|line| {
                line.iter().map(|ch| (ch.min_y + ch.max_y) / 2.0).sum::<f32>() / line.len() as f32
            })
            .collect();
        let total_pitch_diff: f32 = line_centers
            .windows(2)
            .map(|w| (w[1] - w[0]).max(0.0))
            .sum();
        let avg_line_pitch = total_pitch_diff / (line_centers.len() - 1) as f32;
        detected_line_spacing = (avg_line_pitch - font_size_px as f32).max(0.0);
    }

    let mut detected_indent_em = 0.0f32;
    if lines.len() >= 2 && font_size_px > 0 {
        let line1_min_x = lines[0].iter().map(|c| c.min_x).fold(f32::INFINITY, f32::min);
        let min_other_x = lines[1..]
            .iter()
            .flat_map(|line| line.iter().map(|c| c.min_x))
            .fold(f32::INFINITY, f32::min);

        if line1_min_x.is_finite()
            && min_other_x.is_finite()
            && line1_min_x > min_other_x + font_size_px as f32 * 0.8
        {
            detected_indent_em = ((line1_min_x - min_other_x) / font_size_px as f32).round().max(0.0);
        }
    }

    let mut raw_text = String::new();
    for (i, line) in trimmed_lines.iter().enumerate() {
        if i > 0 {
            raw_text.push('\n');
        }
        for c in line {
            raw_text.push(c.ch);
        }
    }

    let clean_text = strip_tag_syntax(&raw_text);
    (clean_text, font_size_px, detected_line_spacing, detected_indent_em)
}

fn extract_pdf_page_tags(
    page_chars: &[ExtractedChar],
    page_index: usize,
    dpi: u32,
    img_width: u32,
    img_height: u32,
    img: &mut image::RgbImage,
    exclude_rects: &[RectPx],
) -> Vec<TextRegion> {
    let matches = scan_text_tags_on_page(page_chars);
    let scale = dpi as f32 / 72.0;

    let mut regions = Vec::new();

    for m in matches {
        // 横向并集仍用 loose（标签整体宽度/位置）；纵向改取紧包围盒：
        // LibreOffice/Word 导出的 PDF 里 `{`、`}`、`:` 等标点可能被异常字体
        // 矩阵撑到整行甚至整表，按 loose 并集会一次擦掉多条表格线。
        let mut x_spans: Vec<(f32, f32)> = Vec::new();
        let mut y_spans: Vec<(f32, f32)> = Vec::new();
        let mut font_sizes = Vec::new();
        let mut tag_chars: Vec<&ExtractedChar> = Vec::new();
        // 有效字形在 page_chars 中的下标，与 tag_chars 严格一一对应。
        // 供逐字形擦除使用：匹配范围内可能夹着零尺寸的 `\r`/`\n`
        //（scan_text_tags_on_page 已剔除），它们不参与擦除。
        let mut tag_idxs: Vec<usize> = Vec::new();

        for k in m.start_char_idx..=m.end_char_idx {
            if k < page_chars.len() {
                let e = &page_chars[k];
                if e.max_x > e.min_x && e.max_y > e.min_y {
                    x_spans.push((e.min_x, e.max_x));
                    y_spans.push(e.ink_v_span());
                    if e.font_size_pt > 0.0 {
                        font_sizes.push(e.font_size_pt);
                    }
                    tag_chars.push(e);
                    tag_idxs.push(k);
                }
            }
        }

        // 没有任何有效字形（全为零宽高/控制符）：跳过该标签
        if tag_idxs.is_empty() {
            continue;
        }

        // 高度离群的字形剔除（防御异常字体矩阵）：以中位数 2 倍为界；
        // 全部离群时退回全量，保证仍能算出区域矩形。
        // 该过滤只作用于下面的区域矩形（x/y/w/h）与 overlaps_cell 判定，
        // 不影响擦除：擦除已改为逐字形，合法的大字号字形不会因被剔除而残留。
        let mut heights: Vec<f32> = y_spans
            .iter()
            .map(|(a, b)| b - a)
            .filter(|h| *h > 0.0)
            .collect();
        heights.sort_by(f32::total_cmp);
        let median_h = heights.get(heights.len() / 2).copied().unwrap_or(0.0);
        let mut usable: Vec<(f32, f32)> = y_spans
            .iter()
            .copied()
            .filter(|(a, b)| median_h <= 0.0 || (b - a) <= median_h * 2.0)
            .collect();
        if usable.is_empty() {
            usable = y_spans;
        }

        // 标签字号：纯 ASCII 标签同样可能受异常字体矩阵影响（`scaled_font_size`
        // 报到 200+）；不可信字号置 0，让区域回退到全局主字号（见下方高度处理）。
        let avg_fs = if !font_sizes.is_empty() {
            font_sizes.iter().sum::<f32>() / font_sizes.len() as f32
        } else {
            0.0
        };
        let raw_fs = resolve_font_size_px(&tag_chars, avg_fs, scale);
        let font_size = if font_size_plausible(&tag_chars, raw_fs) { raw_fs } else { 0 };

        let min_x = x_spans.iter().map(|&(a, _)| a).fold(f32::INFINITY, f32::min);
        let max_x = x_spans.iter().map(|&(_, b)| b).fold(f32::NEG_INFINITY, f32::max);
        // 纵向：字号可信时用紧包围盒（与擦除口径一致）；不可信（0，引擎用全局
        // 主字号）时退回 loose 行框——tight 墨迹框往往只有 0.5–0.7 倍字号，
        // 小盒子放不下全局字号，手写会被裁。
        let (min_y, max_y) = if font_size > 0 {
            (
                usable.iter().map(|&(a, _)| a).fold(f32::INFINITY, f32::min),
                usable.iter().map(|&(_, b)| b).fold(f32::NEG_INFINITY, f32::max),
            )
        } else {
            (
                tag_chars.iter().map(|c| c.min_y).fold(f32::INFINITY, f32::min),
                tag_chars.iter().map(|c| c.max_y).fold(f32::NEG_INFINITY, f32::max),
            )
        };

        // 像素坐标（原点在左上角）
        let x_px = min_x.round() as i32;
        let y_px = min_y.round() as i32;
        let w_px = (max_x - min_x).round().max(1.0) as i32;
        // 高度下限：字号可信时按「字号 + 6」补（与单元格区域一致），否则用
        // loose 行框——ASCII 标签的 tight 框通常装不下按字号渲染的手写字。
        let raw_h = (max_y - min_y).round().max(1.0) as i32;
        let h_px = if font_size > 0 { raw_h.max(font_size + 6) } else { raw_h };

        let x = x_px.max(0).min(img_width.saturating_sub(1) as i32);
        let y = y_px.max(0).min(img_height.saturating_sub(1) as i32);
        let w = w_px.max(1).min((img_width as i32).saturating_sub(x).max(1));
        let h = h_px.max(1).min((img_height as i32).saturating_sub(y).max(1));

        // 表格单元格内的标签由单元格区域接管：仍按字形擦除标签（单元格路径只
        // 擦除命中的正文汉字，`{{`/`}}`/前缀等模板字符会残留在底图上），但不
        // 生成独立区域，避免与单元格区域重复。判定用重叠而非中心包含：标签框
        // 比单元格正文包围盒更宽（含前缀字符），中心可能落在单元格矩形之外。
        let overlaps_cell = exclude_rects.iter().any(|r| {
            x < r.x + r.w && x + w > r.x && y < r.y + r.h && y + h > r.y
        });

        // 擦除改为逐字形（glyph 级），bbox 只服务区域矩形与 overlaps_cell：
        // 1. 有 tight 的字形（`tight_max_y > tight_min_y`）按自身紧包围盒纵向擦白、
        //    横向 loose + 2px pad（[`erase_char_boxes`]）：中位数过滤不再影响擦除，
        //    标签里合法的大字号字形（高度 > 2× 中位数）会按自身范围擦净；
        // 2. tight 缺失的畸形字形（`ink_v_span()` 会回退 loose，异常字体矩阵下可能
        //    被撑到整页）纵向钳到本标签中位数过滤后的区域矩形，否则逐字形擦会拉出
        //    全高白带、切断表格线；横向仍是 loose + 2px pad（[`erase_char_boxes_clamped_y`]）；
        // 3. 跨格误配（`{{` 在左格、`}}` 在右格等文本层顺序错位）时只擦各字形，
        //    不会把两格之间的表格竖线/其他内容整块抹掉；真正跨行的标签仍由
        //    scan_text_tags_on_page 拒绝；
        // 4. 标签字符之间的空白（字距、上下留白）不再被涂白——那里本是背景，
        //    保留它们才能保住穿过标签行的表格线。
        let (tight_idxs, loose_idxs): (Vec<usize>, Vec<usize>) = tag_idxs
            .iter()
            .copied()
            .partition(|&k| {
                page_chars
                    .get(k)
                    .is_some_and(|c| c.tight_max_y > c.tight_min_y)
            });
        if !tight_idxs.is_empty() {
            erase_char_boxes(img, page_chars, &tight_idxs, 2);
        }
        if !loose_idxs.is_empty() {
            // 钳位取「中位数过滤后的行框」(min_y..max_y)，不含上面为字号补的
            // 余量：无 tight 的字形只能按标签正常行框擦，否则补高后会连带擦掉
            // 行框下方的表格线。右端开区间。
            erase_char_boxes_clamped_y(
                img,
                page_chars,
                &loose_idxs,
                2,
                (min_y, max_y),
            );
        }

        if overlaps_cell {
            continue;
        }

        let clean_text = strip_tag_syntax(&m.inner_text);

        regions.push(TextRegion {
            x,
            y,
            w,
            h,
            text: clean_text,
            printed: false,
            page: (page_index + 1) as i32,
            font_size,
            ..TextRegion::default()
        });
    }

    regions
}

/// 合并高亮区域与文本标签区域，并从 PDF 字符层中提取高亮框内部文字与字号。
pub fn combine_page_regions(
    highlight_boxes: Vec<BoundingBox>,
    tag_regions: Vec<TextRegion>,
    page_chars: &[ExtractedChar],
    page_num: i32,
    scale: f32,
) -> Vec<TextRegion> {
    let mut color_map: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut next_role_id = 2u32;
    combine_page_regions_with_role_map(
        highlight_boxes,
        tag_regions,
        page_chars,
        page_num,
        scale,
        &mut color_map,
        &mut next_role_id,
    )
}

pub fn combine_page_regions_with_role_map(
    highlight_boxes: Vec<BoundingBox>,
    tag_regions: Vec<TextRegion>,
    page_chars: &[ExtractedChar],
    page_num: i32,
    scale: f32,
    color_map: &mut std::collections::HashMap<String, u32>,
    next_role_id: &mut u32,
) -> Vec<TextRegion> {
    let mut final_regions: Vec<TextRegion> = Vec::new();
    let mut matched_tags = vec![false; tag_regions.len()];

    for b in highlight_boxes {
        let bx = b.min_x as i32;
        let by = b.min_y as i32;
        let bw = b.width() as i32;
        let bh = b.height() as i32;

        let (role_id, highlight) = if let Some(c) = &b.highlight {
            let rid = *color_map.entry(c.clone()).or_insert_with(|| {
                let id = *next_role_id;
                *next_role_id += 1;
                id
            });
            (rid, Some(c.clone()))
        } else {
            (0, None)
        };

        // 从字符中提取文字与字号、行距、缩进
        let (extracted_text, detected_font_size, detected_line_spacing, detected_indent_em) =
            extract_text_and_font_size_for_box(page_chars, &b, scale);

        // 查找是否包含或重叠某个 tag_region
        let mut tag_text = String::new();
        let mut tag_font_size = 0;
        for (t_idx, tag) in tag_regions.iter().enumerate() {
            if matched_tags[t_idx] {
                continue;
            }
            let overlap_x = (bx + bw).min(tag.x + tag.w) - bx.max(tag.x);
            let overlap_y = (by + bh).min(tag.y + tag.h) - by.max(tag.y);
            if overlap_x > 0 && overlap_y > 0 {
                matched_tags[t_idx] = true;
                if !tag.text.is_empty() {
                    tag_text = tag.text.clone();
                    tag_font_size = tag.font_size;
                }
            }
        }

        let (text, font_size, line_spacing, indent_em) = if !extracted_text.is_empty() {
            (
                extracted_text,
                detected_font_size,
                if detected_line_spacing > 0.0 {
                    Some(detected_line_spacing)
                } else {
                    None
                },
                detected_indent_em,
            )
        } else if !tag_text.is_empty() {
            (tag_text, tag_font_size, None, 0.0)
        } else {
            (String::new(), detected_font_size, None, 0.0)
        };

        final_regions.push(TextRegion {
            x: bx,
            y: by,
            w: bw,
            h: bh,
            text,
            role_id,
            highlight,
            printed: false,
            page: page_num,
            font_size,
            line_spacing,
            indent_em,
            ..TextRegion::default()
        });
    }

    // 剩余未与高亮框重叠的 tag 区域直接作为独立的 TextRegion
    for (t_idx, tag) in tag_regions.into_iter().enumerate() {
        if !matched_tags[t_idx] {
            final_regions.push(tag);
        }
    }

    // 按照从上到下、从左到右排序
    final_regions.sort_by(|a, b| {
        if (a.y - b.y).abs() <= 10 {
            a.x.cmp(&b.x)
        } else {
            a.y.cmp(&b.y)
        }
    });

    final_regions
}

/// 一页的表格处理结果。
#[derive(Debug, Default)]
pub(crate) struct TablePageResult {
    pub regions: Vec<TextRegion>,
    /// 已生成区域的单元格矩形（锚定后的最终区域矩形 + 推断矩形），
    /// 供标签区域排重：只给推断矩形时，单字格/文本反查格的锚定区域可能
    /// 远离列带（表头居中、正文左对齐），格内标签会被误判为表外。
    pub cell_rects: Vec<RectPx>,
    /// 每张（有区域的）表的外包围矩形（供高亮框分流）。
    pub outer_rects: Vec<RectPx>,
    /// 下一页的流起点（本页已消费元素之后的下标；未定位/未完成的表格
    /// 保持指向自身，下一页重走）。
    pub next_start_element: usize,
}

/// 字符集合的紧包围盒纵向并集；全部无有效高度时返回 None。
fn union_tight_y(chars: &[&ExtractedChar]) -> Option<(f32, f32)> {
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for c in chars {
        let (a, b) = c.ink_v_span();
        if b > a {
            lo = lo.min(a);
            hi = hi.max(b);
        }
    }
    if hi > lo { Some((lo, hi)) } else { None }
}

/// 匹配字符的平均原始字号（点）；无有效值时 0。
fn avg_font_size_pt(refs: &[&ExtractedChar]) -> f32 {
    let vals: Vec<f32> = refs
        .iter()
        .map(|c| c.font_size_pt)
        .filter(|s| *s > 0.0 && !s.is_nan())
        .collect();
    if vals.is_empty() { 0.0 } else { vals.iter().sum::<f32>() / vals.len() as f32 }
}

/// 归一化单元格文本：丢弃空白与控制字符（与 docx_tables 的字符流匹配口径一致）。
fn normalized_cell_chars(text: &str) -> Vec<char> {
    text.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect()
}

/// 已定位格字号的整数中位数（空输入返回 None）；用于未定位格的同行/整表兜底。
fn median_i32(vals: &[i32]) -> Option<i32> {
    if vals.is_empty() {
        return None;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_unstable();
    Some(sorted[sorted.len() / 2])
}

/// 一组高度值的中位数（空输入返回 0）；只用于字号合理性判定。
fn median_f32(mut vals: Vec<f32>) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f32::total_cmp);
    vals[vals.len() / 2]
}

/// 字号合理性：pdfium 在异常字体矩阵下会把纯西文格的 `scaled_font_size`
/// 报到实际字号的十几倍（如 200pt 对应 20px 字形）。判定同时看两个尺度：
/// loose 高度中位数（正常文本 loose≈行高/字身，字号不会超过其 3 倍）与
/// tight 高度中位数（异常矩阵撑大的是 loose，墨迹高度仍接近字形；但标点等
/// 窄字形的 tight 可低至 2–3px≈0.07 字号，故 tight 侧放宽到 20 倍）。
/// 两者都通过才可信——既避免「loose 被撑大后放行假字号」，也避免把正常标点格
/// 误杀。tight 全缺失时只能退回 loose 中位数：该情形下无更可靠信号，若 loose
/// 本身被撑大则无法识别（记录为已知边界）。
/// 不可信时调用方回退到 `w:sz`/同行/整表字号；标签路径置 0（全局主字号）。
fn font_size_plausible(refs: &[&ExtractedChar], font_size: i32) -> bool {
    if font_size <= 0 {
        return true;
    }
    let fs = font_size as f32;
    let loose_med = median_f32(refs.iter().map(|c| (c.max_y - c.min_y).max(0.0)).collect());
    if loose_med > 0.0 && fs > loose_med * 3.0 {
        return false;
    }
    let tight: Vec<f32> = refs
        .iter()
        .filter(|c| c.tight_max_y > c.tight_min_y)
        .map(|c| c.tight_max_y - c.tight_min_y)
        .collect();
    if !tight.is_empty() {
        let tight_med = median_f32(tight);
        if tight_med > 0.0 && fs > tight_med * 20.0 {
            return false;
        }
    }
    true
}

/// 单元格文本行数（`\n` 分段，至少 1）。
fn cell_line_count(text: &str) -> usize {
    text.split('\n').count().max(1)
}

/// 区域最小尺寸：保证按 `font_size` 渲染的手写字形能完整落在区域内。
///
/// 区域纵向/横向都按印刷字形 bbox 锚定后，CJK 格没问题（tight 宽高≈字号），
/// 但数字/字母的 tight 高度（数字≈0.7 字号、小写字母≈0.5 字号）与 advance
/// 宽度都明显小于字号：区域会缩小到装不下 `font_size` 的字，手写被裁切。
/// 这里补下限：单行 `font_size + 6` 高、`font_size + 10` 宽（横向 4+4、纵向
/// 2+2 边距 + 字形本身）；多行按行数放宽高度。
/// 宽度不足时按单元格对齐方式扩：左对齐向右扩、居中向两侧、右对齐向左扩，
/// 保持印刷字在区域内的相对位置不变（引擎按 `align` 对齐手写文本）。
///
/// 下限不超过锚定矩形各边的 3 倍：异常字体矩阵下 `scaled_font_size` 可能被
/// 报到 200+（见 [`resolve_font_size_px`]），照字号扩会把区域撑到跨格/跨表；
/// 任一边的下限超过该边锚定尺寸的 3 倍即整体跳过（宽而矮的格子不能只看长边）。
/// 正常数字/字母格的 `fs+10`/`fs+6` 只有锚定尺寸的 1.0–2.0 倍，不受影响。
fn apply_min_region_size(rect: &mut RectPx, font_size: i32, lines: usize, align: i32) {
    let min_w = font_size + 10;
    let min_h = if lines > 1 { font_size * lines as i32 + 6 } else { font_size + 6 };
    if min_w > rect.w.max(1) * 3 || min_h > rect.h.max(1) * 3 {
        return;
    }
    if rect.w < min_w {
        let extra = min_w - rect.w;
        match align {
            1 => rect.x -= extra / 2,
            2 => rect.x -= extra,
            _ => {}
        }
        rect.w = min_w;
    }
    // 纵向只向下扩：顶部保持贴字形（对齐印刷字，避免手写整体上移）。
    if rect.h < min_h {
        rect.h = min_h;
    }
}

/// 未定位格的文本锚定：在「推断矩形行带 + 表横向范围」内找与单元格文本
/// 完全一致的连续字形序列；多处命中取 bbox 中心离 `prefer_x` 最近的一处。
///
/// 单字格不参与字符流匹配（防跨页误匹配），只能走带推断。但推断矩形的
/// 横向列带来自同列已定位格的 bbox——若表头居中、正文左对齐，推断矩形的
/// x 会偏到列中间（当前 E2E 的「丙」偏约 170px）。此时仅按「字形中心落在
/// 推断矩形内」擦不到印刷字；这里用文本在行带内反查真实字形，作为兜底。
///
/// 多字未定位格同理（字符流匹配失败时也只剩中心点兜底）；但多字序列可能
/// 跨格拼接出同样的文本，因此候选序列还要过「横向连续性」闸门：相邻字形
/// 间隙超过字形高度中位数 × 2 + 20px 判为跨格误配。
fn find_cell_glyphs(
    chars: &[ExtractedChar],
    target: &[char],
    band: (f32, f32, f32, f32),
    prefer_x: f32,
    used: &std::collections::HashSet<usize>,
) -> Option<Vec<usize>> {
    if target.is_empty() {
        return None;
    }
    let (y0, y1, x0, x1) = band;
    let seq: Vec<(usize, char)> = chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !used.contains(i) && !c.ch.is_whitespace() && !c.ch.is_control()
        })
        .filter(|(_, c)| {
            let cx = (c.min_x + c.max_x) * 0.5;
            let cy = (c.min_y + c.max_y) * 0.5;
            cx >= x0 && cx <= x1 && cy >= y0 && cy <= y1
        })
        .map(|(i, c)| (i, c.ch))
        .collect();
    let n = target.len();
    if seq.len() < n {
        return None;
    }

    let mut best: Option<(f32, Vec<usize>)> = None;
    for start in 0..=seq.len() - n {
        if !seq[start..start + n]
            .iter()
            .zip(target.iter())
            .all(|((_, c), t)| c == t)
        {
            continue;
        }
        let idxs: Vec<usize> = seq[start..start + n].iter().map(|(i, _)| *i).collect();
        if !glyphs_x_continuous(chars, &idxs) {
            continue;
        }
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for &i in &idxs {
            lo = lo.min(chars[i].min_x);
            hi = hi.max(chars[i].max_x);
        }
        let d = ((lo + hi) * 0.5 - prefer_x).abs();
        if best.as_ref().is_none_or(|(bd, _)| d < *bd) {
            best = Some((d, idxs));
        }
    }
    best.map(|(_, idxs)| idxs)
}

/// 命中字形的横向连续性闸门：按 min_x 排序后，相邻字形间隙不得超过
/// 字形高度中位数 × 2 + 20px（≈一个行距）。正常字距只有 0–几 px；
/// 跨格/跨列拼接出来的「假序列」会留下一个大间隙。
fn glyphs_x_continuous(chars: &[ExtractedChar], idxs: &[usize]) -> bool {
    if idxs.len() < 2 {
        return true;
    }
    let mut heights: Vec<f32> = idxs
        .iter()
        .map(|&i| {
            let (a, b) = chars[i].ink_v_span();
            (b - a).max(1.0)
        })
        .collect();
    heights.sort_by(f32::total_cmp);
    let limit = heights[heights.len() / 2] * 2.0 + 20.0;
    let mut sorted: Vec<usize> = idxs.to_vec();
    sorted.sort_by(|&a, &b| chars[a].min_x.total_cmp(&chars[b].min_x));
    sorted.windows(2).all(|w| chars[w[1]].min_x - chars[w[0]].max_x <= limit)
}

/// 处理一页上的所有表格：定位 → 擦字 → 生成单元格 TextRegion。
/// `start_element` 为本页在 body 流中的起点（上一页的 next_start_element）。
/// located_on_page == false 的表整表跳过（不定位出区域、不擦除、不推断矩形），
/// 但流位置（next_start_element）由 locate 结果决定，与是否输出区域无关。
/// 无表格或整表未命中时返回空结果（表格保留印刷底图）。
// 参数是页处理管线的正交输入（流/视图/字符/页号/DPI/角色状态/图像），
// 收益不抵为凑参数上限重组结构体的改动面，保持显式传参
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_tables_on_page(
    stream: &[BodyElement],
    views: &[TableView],
    chars: &[ExtractedChar],
    start_element: usize,
    page_num: i32,
    dpi: u32,
    color_map: &mut std::collections::HashMap<String, u32>,
    next_role_id: &mut u32,
    img: &mut image::RgbImage,
) -> TablePageResult {
    let scale = dpi as f32 / 72.0;
    let (matches, next_start_element) =
        docx_tables::locate_tables_on_page(stream, views, chars, start_element);
    let mut result = TablePageResult { next_start_element, ..TablePageResult::default() };

    for view in views {
        let Some(m) = matches.iter().find(|m| m.table_index == view.index) else { continue };
        // 本页未定位的表（整表在更早/更晚页）：不生成区域、不擦除、不推断矩形。
        if !m.located_on_page {
            continue;
        }
        // 行主序扁平展开：flat_cells / flat_matches / rects 三者下标一一对应
        //（均按 view.rows 迭代顺序展开，含续行格占位）。
        let mut flat_cells: Vec<&docx_tables::TableCellView> = Vec::new();
        // 每个扁平格所属行号：未定位格的纯西文/数字格没有可解析的全角字形，
        // 字号要退到同行已定位格（见下方 row_font_px）。
        let mut cell_row: Vec<usize> = Vec::new();
        for (r_idx, row) in view.rows.iter().enumerate() {
            for cell in &row.cells {
                flat_cells.push(cell);
                cell_row.push(r_idx);
            }
        }
        let flat_matches: Vec<Option<&docx_tables::CellMatch>> = m
            .row_matches
            .iter()
            .flat_map(|rm| rm.iter())
            .map(|cm| cm.as_ref())
            .collect();
        let rects = docx_tables::infer_cell_rects(view, m, chars);
        if rects.iter().all(|r| r.is_none()) {
            continue; // 整表未命中：保留印刷底图
        }

        // 已定位格的字号（像素）：区域最小尺寸要用；未定位格的纯西文/数字格
        // 也用它兜底（否则 font_size = 0，引擎退回全局主字号，与表格字号不符）。
        let mut cell_font_px: Vec<i32> = vec![0; flat_cells.len()];
        let mut row_font_samples: Vec<Vec<i32>> = vec![Vec::new(); view.rows.len()];
        let mut table_font_samples: Vec<i32> = Vec::new();
        for (idx, cm) in flat_matches.iter().enumerate() {
            let Some(cm) = cm else { continue };
            let refs: Vec<&ExtractedChar> =
                cm.char_idxs.iter().filter_map(|&k| chars.get(k)).collect();
            let fs = resolve_font_size_px(&refs, avg_font_size_pt(&refs), scale);
            // 异常字体矩阵防御：纯西文格的 scaled_font_size 可能被放大到实际
            // 字号的十几倍（如 200pt 对应 20px 字形）。不可信的字号归零，走
            // 后面的 sz/同行/整表回退链；同时避免它污染同行/整表中位数。
            if fs > 0 && font_size_plausible(&refs, fs) {
                cell_font_px[idx] = fs;
                row_font_samples[cell_row[idx]].push(fs);
                table_font_samples.push(fs);
            }
        }
        let row_font_px: Vec<i32> =
            row_font_samples.iter().map(|v| median_i32(v).unwrap_or(0)).collect();
        let table_font_px = median_i32(&table_font_samples).unwrap_or(0);

        // 参与生成区域的单元格：非续行、非灰高亮、非空文本且矩形可得（区域与排重矩形同源）
        let cells_on_page: Vec<(usize, RectPx)> = flat_cells
            .iter()
            .zip(rects.iter())
            .enumerate()
            .filter(|(_, (c, r))| {
                c.v_merge != crate::core::docx_io::CellVMerge::Continue
                    && !c.skip_printed
                    && !c.text.trim().is_empty()
                    && r.is_some()
            })
            .filter_map(|(i, (_, r))| r.map(|r| (i, r)))
            .collect();

        // 已被字符流匹配占用的下标：未定位格的文本兜底不得再擦这些字形
        //（尤其灰高亮 skip_printed 格，其印刷字必须保留）。
        let mut used: std::collections::HashSet<usize> = flat_matches
            .iter()
            .filter_map(|cm| *cm)
            .flat_map(|cm| cm.char_idxs.iter().copied())
            .collect();
        // 灰高亮格可能未参与匹配（单字格等），但其印刷字同样必须保留：
        // 把落在 skip_printed 格矩形内的字形也加入保护集，防文本兜底误擦。
        let protected: Vec<RectPx> = flat_cells
            .iter()
            .zip(rects.iter())
            .filter(|(c, r)| c.skip_printed && r.is_some())
            .filter_map(|(_, r)| *r)
            .collect();
        if !protected.is_empty() {
            for (k, c) in chars.iter().enumerate() {
                let cx = (c.min_x + c.max_x) * 0.5;
                let cy = (c.min_y + c.max_y) * 0.5;
                if protected.iter().any(|r| {
                    cx >= r.x as f32
                        && cx <= (r.x + r.w) as f32
                        && cy >= r.y as f32
                        && cy <= (r.y + r.h) as f32
                }) {
                    used.insert(k);
                }
            }
        }
        // 本表的横向范围：用已定位格的字符 bbox 估计，供未定位格文本兜底
        // 在表内找字（避免扫到同页正文）。
        let (mut table_x0, mut table_x1) = (f32::INFINITY, f32::NEG_INFINITY);
        for cm in flat_matches.iter().filter_map(|cm| *cm) {
            for &k in &cm.char_idxs {
                if let Some(c) = chars.get(k) {
                    table_x0 = table_x0.min(c.min_x);
                    table_x1 = table_x1.max(c.max_x);
                }
            }
        }
        let has_table_x = table_x1 > table_x0;

        let mut table_regions = Vec::new();
        // 锚定后的最终区域矩形：标签排重要用它（推断矩形可能因列带偏移
        // 落在别处，格内标签会漏判为表外，产生重复的独立标签区域）。
        let mut anchored_rects: Vec<RectPx> = Vec::new();
        for &(i, rect) in &cells_on_page {
            let cell = flat_cells[i];
            let located = flat_matches.get(i).copied().flatten();
            // 命中字符：擦除原印刷字（保留表格线）；字号取命中字符校准值
            let mut font_size = 0i32;
            // 区域矩形：命中格横向仍用 loose bbox 外扩；纵向默认旧行为
            //（rect.y-4 / +8），拿到 tight 后改以字形纵向为锚。
            // 未定位格默认沿用推断矩形（已内缩）。
            let mut region_rect = if located.is_some() {
                RectPx {
                    x: rect.x - 6,
                    y: rect.y - 4,
                    w: rect.w + 12,
                    h: rect.h + 8,
                }
            } else {
                rect
            };

            if let Some(cm) = located {
                erase_char_boxes(img, chars, &cm.char_idxs, 2);
                let refs: Vec<&ExtractedChar> =
                    cm.char_idxs.iter().filter_map(|&k| chars.get(k)).collect();
                font_size = cell_font_px[i];
                // 纵向锚点取字形 tight：loose 是行高，直接按 loose 会让手写上移。
                if let Some((top, bottom)) = union_tight_y(&refs) {
                    region_rect.y = top.round() as i32 - 6;
                    region_rect.h = (bottom - top).round() as i32 + 12;
                }
            } else {
                // 未定位格（单字格/带推断）：先按单元格文本在行带内反查真实
                // 字形——推断矩形的横向列带可能因同列其它格居中而偏移。
                let target = normalized_cell_chars(&cell.text);
                let mut text_match: Option<Vec<usize>> = None;
                // 单字格不参与字符流匹配，多字格也可能因游标/流序失配而未定位：
                // 两类都按文本反查真实字形。多字序列的跨格拼接由
                // find_cell_glyphs 的横向连续性闸门拦下。
                if !target.is_empty() {
                    let (sx0, sx1) = if has_table_x {
                        (
                            table_x0.min(rect.x as f32) - 16.0,
                            table_x1.max((rect.x + rect.w) as f32) + 16.0,
                        )
                    } else {
                        (rect.x as f32 - 32.0, (rect.x + rect.w) as f32 + 32.0)
                    };
                    let prefer_x = rect.x as f32 + rect.w as f32 / 2.0;
                    if let Some(idxs) = find_cell_glyphs(
                        chars,
                        &target,
                        (
                            rect.y as f32 - 6.0,
                            (rect.y + rect.h) as f32 + 6.0,
                            sx0,
                            sx1,
                        ),
                        prefer_x,
                        &used,
                    ) {
                        // 距离闸门：最近的同名序列也不应离推断格太远，防止
                        // 误擦相邻格同名字形；按格宽放宽到 4 倍/200px。
                        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
                        for &k in &idxs {
                            lo = lo.min(chars[k].min_x);
                            hi = hi.max(chars[k].max_x);
                        }
                        if ((lo + hi) * 0.5 - prefer_x).abs()
                            <= (rect.w as f32 * 4.0).max(200.0)
                        {
                            text_match = Some(idxs);
                        }
                    }
                }

                if let Some(idxs) = text_match {
                    // 占位：同一字形不得再被后续未定位格当作锚点（两格抢一处
                    // 会导致一个字被擦两次、区域锚到别人的字上）。
                    used.extend(idxs.iter().copied());
                    erase_char_boxes(img, chars, &idxs, 2);
                    let refs: Vec<&ExtractedChar> =
                        idxs.iter().filter_map(|&k| chars.get(k)).collect();
                    // 纯西文不猜字号（异常字体矩阵下 scaled_font_size 可能
                    // 是 200+），保留后面的 sz_half_pt 回退。
                    if refs
                        .iter()
                        .any(|c| is_full_width_char(c.ch) && c.glyph_h_pt > 0.0)
                    {
                        font_size =
                            resolve_font_size_px(&refs, avg_font_size_pt(&refs), scale);
                    }
                    let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
                    for &k in &idxs {
                        x0 = x0.min(chars[k].min_x);
                        x1 = x1.max(chars[k].max_x);
                    }
                    if let Some((top, bottom)) = union_tight_y(&refs) {
                        region_rect = RectPx {
                            x: x0.floor() as i32 - 8,
                            y: top.round() as i32 - 6,
                            w: (x1.ceil() - x0.floor()) as i32 + 16,
                            h: (bottom - top).round() as i32 + 12,
                        };
                    }
                } else {
                    // Python 兜底：未定位格按「字形中心落在推断矩形内」逐字擦。
                    // 已被其它格匹配的字形（含灰高亮 skip_printed）不碰。
                    let inside: Vec<usize> = chars
                        .iter()
                        .enumerate()
                        .filter(|(k, _)| !used.contains(k))
                        .filter(|(_, c)| {
                            let cx = (c.min_x + c.max_x) * 0.5;
                            let cy = (c.min_y + c.max_y) * 0.5;
                            cx >= rect.x as f32
                                && cx <= (rect.x + rect.w) as f32
                                && cy >= rect.y as f32
                                && cy <= (rect.y + rect.h) as f32
                        })
                        .map(|(k, _)| k)
                        .collect();
                    if !inside.is_empty() {
                        erase_char_boxes(img, chars, &inside, 2);
                    }
                }
            }
            if font_size <= 0 {
                if let Some(h) = cell.sz_half_pt {
                    font_size = ((h as f32 / 2.0) * scale).round() as i32;
                }
            }
            // 未定位的纯西文/数字格没有全角字形可校准字号（异常字体矩阵下
            // scaled_font_size 可能是 200+），退到同行已定位格、再退到整表字号：
            // 保持与表格一致，且让下面的区域最小尺寸有值可算。
            if font_size <= 0 {
                font_size = row_font_px[cell_row[i]];
            }
            if font_size <= 0 {
                font_size = table_font_px;
            }
            // 区域下限：按字形 bbox 锚定后，数字/字母格的 tight 高度与 advance
            // 宽度都小于字号，区域会小到装不下手写字（横向/纵向裁切）。
            if font_size > 0 {
                apply_min_region_size(
                    &mut region_rect,
                    font_size,
                    cell_line_count(&cell.text),
                    cell.align,
                );
            }
            let (rx, ry) = (region_rect.x.max(0), region_rect.y.max(0));
            let rw = region_rect.w.min(img.width() as i32 - rx).max(1);
            let rh = region_rect.h.min(img.height() as i32 - ry).max(1);
            // 角色映射：高亮色走共享 color_map（与高亮框路径同池）
            let (role_id, highlight) = match &cell.highlight {
                Some(c) => {
                    let rid = *color_map.entry(c.clone()).or_insert_with(|| {
                        let id = *next_role_id;
                        *next_role_id += 1;
                        id
                    });
                    (rid, Some(c.clone()))
                }
                None => (0, None),
            };
            table_regions.push(TextRegion {
                x: rx,
                y: ry,
                w: rw,
                h: rh,
                text: cell.text.clone(),
                role_id,
                highlight,
                printed: cell.printed,
                page: page_num,
                font_size,
                align: cell.align,
                margin_left: Some(4.0),
                margin_right: Some(4.0),
                margin_top: Some(2.0),
                margin_bottom: Some(2.0),
                table_index: Some(view.index as u32),
                ..TextRegion::default()
            });
            anchored_rects.push(RectPx { x: rx, y: ry, w: rw, h: rh });
        }

        if table_regions.is_empty() {
            continue;
        }
        // 外包围 = 单元格矩形并集（外扩 4px）
        if let Some((_, first)) = cells_on_page.first() {
            let mut outer = *first;
            for (_, r) in &cells_on_page[1..] {
                let x0 = outer.x.min(r.x);
                let y0 = outer.y.min(r.y);
                let x1 = (outer.x + outer.w).max(r.x + r.w);
                let y1 = (outer.y + outer.h).max(r.y + r.h);
                outer = RectPx { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
            }
            result.outer_rects.push(RectPx {
                x: outer.x - 4,
                y: outer.y - 4,
                w: outer.w + 8,
                h: outer.h + 8,
            });
        }
        result.cell_rects.extend(cells_on_page.into_iter().map(|(_, r)| r));
        // 追加锚定后的区域矩形：单字格/文本反查格的区域可能不在推断矩形内
        //（表头居中、正文左对齐），只按推断矩形排重会漏掉格内标签。
        result.cell_rects.extend(anchored_rects);
        result.regions.extend(table_regions);
    }
    result
}

/// 入口：PDF 直接渲染；DOCX 先转 PDF。返回逐页 PNG 路径与自动识别的 TextRegion 列表。
pub fn document_to_page_images_with_regions(
    path: &Path,
    out_dir: &Path,
    dpi: u32,
) -> Result<(Vec<PathBuf>, Vec<TextRegion>), DocRenderError> {
    document_to_page_images_opt(path, out_dir, dpi, true)
}

/// 入口：PDF 直接渲染；DOCX 先转 PDF。
/// 可选是否识别并擦除标记区域。若 `extract_regions` 为 false 则完整保留原文档所有颜色、文字与背景（纯底图）。
pub fn document_to_page_images_opt(
    path: &Path,
    out_dir: &Path,
    dpi: u32,
    extract_regions: bool,
) -> Result<(Vec<PathBuf>, Vec<TextRegion>), DocRenderError> {
    let suffix = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match suffix.as_str() {
        "pdf" => pdf_to_images_opt(path, out_dir, dpi, extract_regions),
        "docx" => {
            // 表格解析失败不阻塞导入：退化为纯底图（表格保持印刷）
            let body_stream = crate::core::docx_io::load_body_stream(path).unwrap_or_default();
            let pdf_path = docx_to_pdf(path, out_dir)?;
            pdf_to_images_opt_with_tables(&pdf_path, out_dir, dpi, extract_regions, &body_stream)
        }
        other => Err(DocRenderError::UnsupportedExtension(format!(".{other}"))),
    }
}

/// 入口：PDF 直接渲染；DOCX 先转 PDF。返回逐页 PNG 路径（页序即列表序，纯底图，不擦除高亮，不提取区域）。
pub fn document_to_page_images(
    path: &Path,
    out_dir: &Path,
    dpi: u32,
) -> Result<Vec<PathBuf>, DocRenderError> {
    document_to_page_images_opt(path, out_dir, dpi, false).map(|(paths, _)| paths)
}

/// 把 PDF 逐页栅格化为 PNG，并自动检测标记区域，返回 (文件路径列表, 识别出的 TextRegion 列表)。
pub fn pdf_to_images_with_regions(
    pdf_path: &Path,
    out_dir: &Path,
    dpi: u32,
) -> Result<(Vec<PathBuf>, Vec<TextRegion>), DocRenderError> {
    pdf_to_images_opt(pdf_path, out_dir, dpi, true)
}

/// 把 PDF 逐页栅格化为 PNG。
/// 若 `extract_regions` 为 true 则自动检测高亮色块与标签并擦除、提取 TextRegion 区域；
/// 若为 false 则完整保留原始图像与背景，不擦除也不提取。
pub fn pdf_to_images_opt(
    pdf_path: &Path,
    out_dir: &Path,
    dpi: u32,
    extract_regions: bool,
) -> Result<(Vec<PathBuf>, Vec<TextRegion>), DocRenderError> {
    pdf_to_images_opt_with_tables(pdf_path, out_dir, dpi, extract_regions, &[])
}

/// 同 pdf_to_images_opt，但可传入 docx body 元素流以启用表格识别。
/// 仅 core 内部使用（body 流类型 BodyElement 为 crate 私有）。
pub(crate) fn pdf_to_images_opt_with_tables(
    pdf_path: &Path,
    out_dir: &Path,
    dpi: u32,
    extract_regions: bool,
    body_stream: &[BodyElement],
) -> Result<(Vec<PathBuf>, Vec<TextRegion>), DocRenderError> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| DocRenderError::Other(format!("创建缓存目录失败：{e}")))?;
    let prefix = page_prefix(pdf_path);

    let pdfium = open_pdfium()?;
    let document = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| DocRenderError::Other(format!("打开 PDF 失败：{e}")))?;
    // 清理旧页放在 PDF 成功打开之后：若先清理而新文档打开失败，
    // 旧页已被删除而前端仍引用它们，后续预览会报底图缺失
    clear_stale_pages(out_dir, &prefix);
    let scale = dpi as f32 / 72.0;
    let mut paths = Vec::new();
    let mut all_regions = Vec::new();
    let mut color_map: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut next_role_id = 2u32;
    // body 流的表格视图只依赖文档结构，构建一次供所有页复用
    let views = docx_tables::build_table_views(body_stream);
    // 跨页流游标：本页已消费元素之后的下标，供下一页作为流起点
    //（前页元素不再消耗后页字符，防游标中毒）
    let mut start_element = 0usize;

    for (index, page) in document.pages().iter().enumerate() {
        // 目标像素尺寸：页面点数（1/72 英寸）× dpi/72
        let w_px = (page.width().value * scale).round().max(1.0) as i32;
        let h_px = (page.height().value * scale).round().max(1.0) as i32;
        let bitmap = page
            .render(w_px, h_px, None)
            .map_err(|e| DocRenderError::Other(format!("第 {} 页渲染失败：{e}", index + 1)))?;
        // pdfium-render 0.9 起 `as_image()` 返回 Result（位图格式转换失败不再 panic）
        let image = bitmap
            .as_image()
            .map_err(|e| DocRenderError::Other(format!("第 {} 页位图转换失败：{e}", index + 1)))?;
        let mut rgb_img = image.to_rgb8();

        if extract_regions {
            // 1. 提取页面所有字符对象及其包围盒与字号
            let page_chars = extract_pdf_page_chars(&page, dpi);

            // 0. 表格：定位 + 擦字 + 生成单元格区域（先于标签/高亮，标签排除与高亮分流依赖其矩形）
            let table_result = if views.is_empty() {
                // 无表格：流位置保持不变（显式传递，避免 default 的 0 回退）
                TablePageResult { next_start_element: start_element, ..TablePageResult::default() }
            } else {
                process_tables_on_page(
                    body_stream, &views, &page_chars, start_element, (index + 1) as i32, dpi,
                    &mut color_map, &mut next_role_id, &mut rgb_img,
                )
            };
            start_element = table_result.next_start_element;

            // 2. {{...}}/【...】标签（表格内标签已被单元格区域接管）
            let tag_regions = extract_pdf_page_tags(
                &page_chars,
                index,
                dpi,
                rgb_img.width(),
                rgb_img.height(),
                &mut rgb_img,
                &table_result.cell_rects,
            );

            // 3. 高亮色块分区：表内框（_in_table）不整框擦白（保表格线）、不生成区域，
            //    其残留高亮像素由 erase_highlight_boxes 内的整页像素过滤步骤一并清除。
            //    先按表格分流再换行合并：表内对角相邻的单元格高亮天然满足行尾/行首
            //    签名，若先合并会逃逸表格分流、整框擦白时抹掉表格线；而两个都不被
            //    表格包含的框其并集必不被包含，故对纯表外合并而言两种顺序等价
            let highlight_boxes = detect_highlight_boxes(&rgb_img);
            let (_in_table, mut normal): (Vec<_>, Vec<_>) = highlight_boxes
                .into_iter()
                .partition(|b| table_result.outer_rects.iter().any(|r| rect_contains_box(r, b)));
            // 换行签名合并：规则 3 要求水平重叠 ≥40%，"句子从行中开始、下一行
            // 行首结束"的两行条纹零重叠会被切成上下两块，这里按行尾/行首签名补合
            normal = merge_wrap_line_boxes(normal, &page_chars);
            erase_highlight_boxes(&mut rgb_img, &normal);

            // 4. 表外高亮框 → 区域（原逻辑不变）
            let page_regions = combine_page_regions_with_role_map(
                normal,
                tag_regions,
                &page_chars,
                (index + 1) as i32,
                scale,
                &mut color_map,
                &mut next_role_id,
            );
            all_regions.extend(table_result.regions);
            all_regions.extend(page_regions);
        }

        let path = out_dir.join(format!("{prefix}_{index}.png"));
        rgb_img
            .save_with_format(&path, image::ImageFormat::Png)
            .map_err(|e| DocRenderError::Other(format!("保存 {} 失败：{e}", path.display())))?;
        paths.push(path);
    }
    if paths.is_empty() {
        return Err(DocRenderError::NoPages(pdf_path.display().to_string()));
    }
    Ok((paths, all_regions))
}

/// 把 PDF 逐页栅格化为 PNG，返回按页序排列的文件路径列表（纯底图模式）。
/// 对齐 Python 版 `pdf_to_images`（默认 200 DPI）。
pub fn pdf_to_images(
    pdf_path: &Path,
    out_dir: &Path,
    dpi: u32,
) -> Result<Vec<PathBuf>, DocRenderError> {
    pdf_to_images_opt(pdf_path, out_dir, dpi, false).map(|(paths, _)| paths)
}

/// 页文件名前缀：文档名（不含扩展名），清理非法字符避免跨平台问题。
fn page_prefix(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "page".to_string())
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
            c
        } else {
            '_'
        })
        .collect()
}

/// 清理同前缀的旧页文件，避免旧文档页数混入新导入结果。
/// 精确匹配 `{prefix}_{页号}.png`：仅按前缀匹配会误删"报告2_0.png"这类
/// 同名开头但属于其他文档的页文件。
fn clear_stale_pages(out_dir: &Path, prefix: &str) {
    if let Ok(rd) = std::fs::read_dir(out_dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_stale = name
                .strip_suffix(".png")
                .and_then(|base| base.strip_prefix(prefix))
                .and_then(|rest| rest.strip_prefix('_'))
                .is_some_and(|page_no| {
                    !page_no.is_empty() && page_no.bytes().all(|b| b.is_ascii_digit())
                });
            if is_stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// 嵌入在二进制中的各平台 pdfium 动态库（在编译期由 build.rs 注入）
const EMBEDDED_PDFIUM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/embedded_pdfium.bin"));

/// 获取运行时自解压的目标路径
fn get_runtime_extracted_pdfium_path() -> Option<PathBuf> {
    let filename = if cfg!(target_os = "windows") {
        "pdfium.dll"
    } else if cfg!(target_os = "macos") {
        "libpdfium.dylib"
    } else {
        "libpdfium.so"
    };

    let base_dir = std::env::temp_dir().join("handwrite_sim_runtime");
    if std::fs::create_dir_all(&base_dir).is_err() {
        return None;
    }
    Some(base_dir.join(filename))
}

/// 把一次 Pdfium 绑定结果规约为可用的 `Pdfium` 句柄。
///
/// pdfium-render 0.9 起把库绑定提升为进程级全局单例（内部 `OnceCell`）：
/// 第二次调用 `bind_to_library` / `bind_to_system_library` 必定返回
/// `PdfiumLibraryBindingsAlreadyInitialized`。这并不代表加载失败——库在第一次
/// 就已成功加载，此处直接复用全局绑定即可（`Pdfium` 仅是持有可选字体提供者的
/// 轻量句柄，本项目未自定义字体提供者，重建不会丢状态）。
/// `open_pdfium` 每次导入 PDF 都会被调用，不做这个转换会在第二次导入时误报
/// 「pdfium 加载失败」。
fn pdfium_handle_from_bind(
    bound: Result<
        Box<dyn pdfium_render::prelude::PdfiumLibraryBindings>,
        pdfium_render::prelude::PdfiumError,
    >,
) -> Result<pdfium_render::prelude::Pdfium, pdfium_render::prelude::PdfiumError> {
    use pdfium_render::prelude::{Pdfium, PdfiumError};

    match bound {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Ok(Pdfium::default()),
        Err(e) => Err(e),
    }
}

/// 打开 pdfium 动态库：
/// 1. 优先使用 exe 目录或当前工作目录下的外部动态库（若用户手动放入）；
/// 2. 尝试系统已安装的共享库；
/// 3. 若均无，自动解压内置编译的 64 位 pdfium 动态库到系统临时目录并透明加载！
fn open_pdfium(
) -> Result<pdfium_render::prelude::Pdfium, DocRenderError> {
    use pdfium_render::prelude::*;

    let mut load_errors: Vec<String> = Vec::new();

    // 1. 外部候选路径探测（exe 同级目录与当前工作目录）
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            candidates.push(dir.join("pdfium.dll"));
            candidates.push(dir.join("libpdfium.so"));
            candidates.push(dir.join("libpdfium.dylib"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("pdfium.dll"));
        candidates.push(cwd.join("libpdfium.so"));
        candidates.push(cwd.join("libpdfium.dylib"));
    }

    for candidate in candidates {
        if candidate.is_file() {
            match pdfium_handle_from_bind(Pdfium::bind_to_library(&candidate)) {
                Ok(pdfium) => return Ok(pdfium),
                Err(e) => {
                    load_errors.push(format!("加载外部库 {} 失败: {e}", candidate.display()));
                }
            }
        }
    }

    // 2. 尝试系统默认库
    if let Ok(pdfium) = pdfium_handle_from_bind(Pdfium::bind_to_system_library()) {
        return Ok(pdfium);
    }

    // 3. 自动自解压内置的 64 位 pdfium 动态库
    if !EMBEDDED_PDFIUM.is_empty() {
        if let Some(target_path) = get_runtime_extracted_pdfium_path() {
            // 如果已存在且大小一致，直接复用；否则原子落盘。
            // 不能直接 `std::fs::write(target)`：cargo nextest 每个用例是独立进程，
            // 多个进程同时自解压同一路径时，先 truncate 再写会让另一个进程
            // `bind_to_library` 读到半截文件（Linux 实测 "file too short"）。
            // 先写进程私有临时文件再 rename：目标要么不存在、要么是完整文件。
            let need_write = match std::fs::metadata(&target_path) {
                Ok(meta) => meta.len() != EMBEDDED_PDFIUM.len() as u64,
                Err(_) => true,
            };

            if need_write {
                // 临时名带 pid + 纳秒，避免同进程并发调用也互相踩踏
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let tmp_path = target_path.with_extension(format!(
                    "tmp-{}-{stamp}",
                    std::process::id()
                ));
                if std::fs::write(&tmp_path, EMBEDDED_PDFIUM).is_ok() {
                    // POSIX 下 rename 覆盖旧文件是原子操作；Windows 下目标已存在
                    // 会失败——此时大小正确说明别的进程已落盘，直接用；仍不对
                    // （历史残留的半截文件）则删掉重试一次。
                    let mut renamed = std::fs::rename(&tmp_path, &target_path).is_ok();
                    if !renamed {
                        let size_ok = std::fs::metadata(&target_path)
                            .map(|m| m.len() == EMBEDDED_PDFIUM.len() as u64)
                            .unwrap_or(false);
                        if !size_ok {
                            let _ = std::fs::remove_file(&target_path);
                            renamed = std::fs::rename(&tmp_path, &target_path).is_ok();
                        }
                    }
                    if !renamed {
                        let _ = std::fs::remove_file(&tmp_path);
                    }
                }
            }

            if target_path.is_file() {
                match pdfium_handle_from_bind(Pdfium::bind_to_library(&target_path)) {
                    Ok(pdfium) => return Ok(pdfium),
                    Err(e) => {
                        load_errors.push(format!("加载内置自解压库 {} 失败: {e}", target_path.display()));
                    }
                }
            }
        }
    }

    let detail = if load_errors.is_empty() {
        "未找到可用的 pdfium 动态库".to_string()
    } else {
        load_errors.join("；")
    };
    Err(DocRenderError::PdfiumUnavailable(detail))
}


/// 把 DOCX 转成 PDF（Word COM 优先，LibreOffice 兜底）。对齐 Python 版 `docx_to_pdf`。
pub fn docx_to_pdf(docx_path: &Path, out_dir: &Path) -> Result<PathBuf, DocRenderError> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| DocRenderError::Other(format!("创建缓存目录失败：{e}")))?;
    let stem = docx_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "document".to_string());
    let pdf_path = out_dir.join(format!("{stem}.pdf"));
    let _ = std::fs::remove_file(&pdf_path);

    #[cfg(target_os = "windows")]
    {
        let script = word_com_script(docx_path, &pdf_path);
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        match run_with_timeout(&mut cmd, Duration::from_secs(300)) {
            Ok(true) if pdf_path.is_file() => return Ok(pdf_path),
            _ => {} // Word 未安装或转换失败，继续尝试 LibreOffice
        }
    }

    let soffice = find_soffice();
    if let Some(soffice) = soffice {
        let mut cmd = Command::new(&soffice);
        cmd.args(["--headless", "--convert-to", "pdf"])
            .arg("--outdir")
            .arg(out_dir)
            .arg(docx_path);
        let _ = run_with_timeout(&mut cmd, Duration::from_secs(300));
        if pdf_path.is_file() {
            return Ok(pdf_path);
        }
    }

    Err(DocRenderError::DocxConversionUnavailable)
}

/// 查找 LibreOffice 可执行文件（PATH + Windows 常见安装目录）。
fn find_soffice() -> Option<PathBuf> {
    if let Some(p) = which("soffice") {
        return Some(p);
    }
    if let Some(p) = which("libreoffice") {
        return Some(p);
    }
    #[cfg(target_os = "windows")]
    for base in [
        r"C:\Program Files\LibreOffice\program\soffice.exe",
        r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
    ] {
        let p = PathBuf::from(base);
        if p.is_file() {
            return Some(p);
        }
    }
    // macOS 的 LibreOffice 默认不在 PATH 里
    #[cfg(target_os = "macos")]
    for base in [
        "/Applications/LibreOffice.app/Contents/MacOS/soffice",
        "/opt/homebrew/bin/soffice",
        "/usr/local/bin/soffice",
    ] {
        let p = PathBuf::from(base);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// 极简 PATH 查找（避免引入 which crate）。
fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let ext = cfg!(target_os = "windows").then_some(".exe");
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        if let Some(ext) = ext {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 带超时的进程运行（返回是否成功退出）。Rust 标准库无内置超时，轮询实现。
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<bool, String> {
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    return Err("转换超时".into());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// 生成调用 Word COM 另存为 PDF 的 PowerShell 脚本（17 = wdFormatPDF）。
/// 对齐 Python 版 `_word_com_script`。
/// 退出码显式化：COM 拉起的 Word 在最后一个文档关闭后可能自行退出，
/// 此时 Quit() 抛 RPC 0x800706BE；且 powershell -Command 下即使异常被
/// try/catch 捕获，退出码仍会被置 1，覆盖成功的转换。故收尾以 PDF 文件
/// 是否存在显式决定退出码（调用方同样校验退出码 + 文件存在）。
#[cfg(target_os = "windows")]
fn word_com_script(docx_path: &Path, pdf_path: &Path) -> String {
    let src = docx_path.display().to_string().replace('\'', "''");
    let dst = pdf_path.display().to_string().replace('\'', "''");
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $word = New-Object -ComObject Word.Application\n\
         $word.Visible = $false\n\
         try {{\n\
         \x20 $doc = $word.Documents.Open('{src}', $false, $true)\n\
         \x20 $doc.SaveAs([ref]'{dst}', [ref]17)\n\
         \x20 $doc.Close($false)\n\
         }} finally {{\n\
         \x20 try {{ $word.Quit() }} catch {{ }}\n\
         }}\n\
         if (Test-Path '{dst}') {{ exit 0 }} else {{ exit 1 }}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_extension_rejected() {
        let err = document_to_page_images(Path::new("a.txt"), Path::new("out"), 200).unwrap_err();
        assert!(matches!(err, DocRenderError::UnsupportedExtension(_)));
    }

    #[test]
    fn page_prefix_sanitized() {
        assert_eq!(page_prefix(Path::new("我的 文档:v2.pdf")), "我的_文档_v2");
    }

    /// Quit 必须容错且退出码显式化：COM 拉起的 Word 在最后一个文档关闭后可能
    /// 自行退出，Quit() 抛 RPC 0x800706BE；而 powershell -Command 下即使异常被
    /// try/catch 捕获，退出码仍会变 1，覆盖成功的转换，故脚本须以 PDF 存在性
    /// 显式决定退出码。
    #[cfg(target_os = "windows")]
    #[test]
    fn word_com_script_quit_is_tolerant_and_exit_is_explicit() {
        let script = word_com_script(Path::new("a'b.docx"), Path::new("c'd.pdf"));
        assert!(script.contains("try { $word.Quit() } catch { }"), "脚本：{script}");
        assert!(
            script.contains("if (Test-Path 'c''d.pdf') { exit 0 } else { exit 1 }"),
            "脚本：{script}"
        );
        assert!(script.contains("a''b.docx") && script.contains("c''d.pdf"), "脚本：{script}");
    }

    #[test]
    fn test_highlight_pixel_classifier() {
        // 标准高亮色
        assert!(is_highlight_pixel(255, 255, 0)); // 黄色
        assert!(is_highlight_pixel(0, 255, 0)); // 绿色
        assert!(is_highlight_pixel(0, 255, 255)); // 青色
        assert!(is_highlight_pixel(255, 0, 255)); // 品红
        assert!(is_highlight_pixel(255, 105, 180)); // 粉红
        assert!(is_highlight_pixel(100, 180, 255)); // 浅蓝
        assert!(is_highlight_pixel(255, 80, 80)); // 浅红

        // 灰度/黑白背景与文字
        assert!(!is_highlight_pixel(255, 255, 255)); // 纯白
        assert!(!is_highlight_pixel(0, 0, 0)); // 纯黑
        assert!(!is_highlight_pixel(30, 30, 30)); // 深灰文字
        assert!(!is_highlight_pixel(128, 128, 128)); // 灰色
        assert!(!is_highlight_pixel(240, 240, 240)); // 浅灰背景
        assert!(!is_highlight_pixel(200, 205, 202)); // 轻微抗锯齿灰边
    }

    #[test]
    fn test_detect_highlight_boxes_and_erase() {
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));

        // 绘制一个黄色高亮矩形区域：(50, 60), 宽 100, 高 30
        for y in 60..(60 + 30) {
            for x in 50..(50 + 100) {
                img.put_pixel(x, y, image::Rgb([255, 255, 0]));
            }
        }

        // 绘制一个青色高亮矩形区域：(200, 150), 宽 80, 高 20
        for y in 150..(150 + 20) {
            for x in 200..(200 + 80) {
                img.put_pixel(x, y, image::Rgb([0, 255, 255]));
            }
        }

        // 绘制一个微小噪声噪点：5x5（应被过滤）
        for y in 10..15 {
            for x in 10..15 {
                img.put_pixel(x, y, image::Rgb([255, 0, 0]));
            }
        }

        let boxes = detect_highlight_boxes(&img);
        assert_eq!(boxes.len(), 2, "应检测到 2 个有效高亮框并过滤噪点");

        // 验证第一个黄色框
        let b1 = boxes.iter().find(|b| b.min_x == 50 && b.min_y == 60).unwrap();
        assert_eq!(b1.width(), 100);
        assert_eq!(b1.height(), 30);

        // 验证第二个青色框
        let b2 = boxes.iter().find(|b| b.min_x == 200 && b.min_y == 150).unwrap();
        assert_eq!(b2.width(), 80);
        assert_eq!(b2.height(), 20);

        // 测试擦除
        erase_highlight_boxes(&mut img, &boxes);

        // 擦除后，高亮区域应变为纯白色 (255, 255, 255)
        for y in 60..(60 + 30) {
            for x in 50..(50 + 100) {
                assert_eq!(img.get_pixel(x, y), &image::Rgb([255, 255, 255]));
            }
        }
        for y in 150..(150 + 20) {
            for x in 200..(200 + 80) {
                assert_eq!(img.get_pixel(x, y), &image::Rgb([255, 255, 255]));
            }
        }
    }

    #[test]
    fn test_scan_text_tags() {
        let text1: Vec<char> = "请在此处手写：{{ 签名 }}，祝好！".chars().collect();
        let matches1 = scan_text_tags(&text1);
        assert_eq!(matches1.len(), 1);
        assert_eq!(matches1[0].inner_text, "签名");

        let text2: Vec<char> = "意见：【同意批准】 日期：【2026-09-02】".chars().collect();
        let matches2 = scan_text_tags(&text2);
        assert_eq!(matches2.len(), 2);
        assert_eq!(matches2[0].inner_text, "同意批准");
        assert_eq!(matches2[1].inner_text, "2026-09-02");

        let text3: Vec<char> = "空标签：{{}} 以及未闭合标签 {{ 未闭合".chars().collect();
        let matches3 = scan_text_tags(&text3);
        assert_eq!(matches3.len(), 1);
        assert_eq!(matches3[0].inner_text, "");
    }

    #[test]
    fn test_strip_tag_syntax() {
        assert_eq!(strip_tag_syntax("纯文本内容"), "纯文本内容");
        assert_eq!(strip_tag_syntax("{{ 签名 }}"), "签名");
        assert_eq!(strip_tag_syntax("{{手写:张三}}"), "张三");
        assert_eq!(strip_tag_syntax("{{手写1: 李四}}"), "李四");
        assert_eq!(strip_tag_syntax("{{打印: 2026-09-02}}"), "2026-09-02");
        assert_eq!(strip_tag_syntax("【同意批准】"), "同意批准");
        assert_eq!(strip_tag_syntax("【手写：王五】"), "王五");
        assert_eq!(strip_tag_syntax("{{}}"), "");
        assert_eq!(strip_tag_syntax("【】"), "");
        assert_eq!(strip_tag_syntax("   {{  审核通过  }}   "), "审核通过");
        assert_eq!(strip_tag_syntax("前缀 {{手写:内容}} 后缀"), "前缀 内容 后缀");
        assert_eq!(strip_tag_syntax("前缀 【手写：结论】 后缀"), "前缀 结论 后缀");
    }

    #[test]
    fn test_resolve_font_size_calibrates_with_full_width_glyph() {
        // 回归：Word 导出的中文 PDF 中 scaled_font_size 偏大约 6%（11.16pt vs
        // 真实 10.5pt），原文恰好占满行宽的文本在区域内会整行折行放不下。
        // 存在全角字符时用其紧包围盒高度（≈字号）做上限校准，取较小值。
        let scale = 200.0 / 72.0;
        let chars = [
            ExtractedChar {
                ch: '张',
                min_x: 0.0,
                min_y: 0.0,
                max_x: 29.2,
                max_y: 58.7,
                font_size_pt: 11.16,
                glyph_h_pt: 10.18, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '三',
                min_x: 29.2,
                min_y: 0.0,
                max_x: 58.4,
                max_y: 58.7,
                font_size_pt: 11.16,
                glyph_h_pt: 10.19, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '丰',
                min_x: 58.4,
                min_y: 0.0,
                max_x: 87.6,
                max_y: 58.7,
                font_size_pt: 11.16,
                glyph_h_pt: 10.15, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];
        let refs: Vec<&ExtractedChar> = chars.iter().collect();
        assert_eq!(
            resolve_font_size_px(&refs, 11.16, scale),
            (10.19 * scale).round() as i32
        );

        // 纯西文（无全角字符）：保持 scaled 值（西文紧包围盒远小于字号，不可校准）
        let latin = [ExtractedChar {
            ch: 'H',
            min_x: 0.0,
            min_y: 0.0,
            max_x: 18.0,
            max_y: 26.78,
            font_size_pt: 24.0,
            glyph_h_pt: 17.3, tight_min_y: 0.0, tight_max_y: 0.0,
        }];
        let latin_refs: Vec<&ExtractedChar> = latin.iter().collect();
        assert_eq!(
            resolve_font_size_px(&latin_refs, 24.0, scale),
            (24.0 * scale).round() as i32
        );

        // 无字形信息（glyph=0，如旧数据/异常 PDF）：保持 scaled 值
        let no_glyph = [ExtractedChar {
            ch: '字',
            min_x: 0.0,
            min_y: 0.0,
            max_x: 29.2,
            max_y: 58.7,
            font_size_pt: 12.0,
            glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
        }];
        let no_glyph_refs: Vec<&ExtractedChar> = no_glyph.iter().collect();
        assert_eq!(
            resolve_font_size_px(&no_glyph_refs, 12.0, scale),
            (12.0 * scale).round() as i32
        );
    }

    #[test]
    fn test_extract_text_and_font_size_for_box() {
        let scale = 200.0 / 72.0;
        let chars = vec![
            ExtractedChar {
                ch: '张',
                min_x: 100.0,
                min_y: 50.0,
                max_x: 120.0,
                max_y: 70.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '三',
                min_x: 125.0,
                min_y: 50.0,
                max_x: 145.0,
                max_y: 70.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '外',
                min_x: 500.0,
                min_y: 500.0,
                max_x: 520.0,
                max_y: 520.0,
                font_size_pt: 10.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];

        let b1 = BoundingBox::new(95, 45, 150, 75);

        let (text1, fs1, _, _) = extract_text_and_font_size_for_box(&chars, &b1, scale);
        assert_eq!(text1, "张三");
        let expected_fs = (12.0 * scale).round() as i32;
        assert_eq!(fs1, expected_fs);

        // 空高亮框
        let b_empty = BoundingBox::new(300, 300, 350, 330);
        let (text_empty, _, _, _) = extract_text_and_font_size_for_box(&chars, &b_empty, scale);
        assert_eq!(text_empty, "");
    }

    #[test]
    fn test_sort_characters_reading_order() {
        let scale = 200.0 / 72.0;
        // 乱序的多行字符
        let chars = vec![
            ExtractedChar {
                ch: '行',
                min_x: 90.0,
                min_y: 139.0,
                max_x: 105.0,
                max_y: 155.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '一',
                min_x: 70.0,
                min_y: 101.0,
                max_x: 85.0,
                max_y: 116.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '第',
                min_x: 50.0,
                min_y: 100.0,
                max_x: 65.0,
                max_y: 115.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '二',
                min_x: 70.0,
                min_y: 141.0,
                max_x: 85.0,
                max_y: 156.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '行',
                min_x: 90.0,
                min_y: 99.0,
                max_x: 105.0,
                max_y: 114.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '第',
                min_x: 50.0,
                min_y: 140.0,
                max_x: 65.0,
                max_y: 155.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];

        let b = BoundingBox::new(45, 95, 110, 160);

        let (text, _, _, _) = extract_text_and_font_size_for_box(&chars, &b, scale);
        assert_eq!(text, "第一行\n第二行");
    }

    #[test]
    fn test_merge_four_consecutive_line_highlight_boxes() {
        // 4 行高亮框，每行宽 300，高 20，间距 25px
        let boxes = vec![
            BoundingBox::with_highlight(100, 50, 400, 70, "yellow"),
            BoundingBox::with_highlight(100, 95, 400, 115, "yellow"),
            BoundingBox::with_highlight(100, 140, 400, 160, "yellow"),
            BoundingBox::with_highlight(100, 185, 400, 205, "yellow"),
        ];

        let merged = merge_close_boxes(boxes);
        assert_eq!(merged.len(), 1, "4 行间距 25px 的连续同色高亮框应合并为 1 个段落包围盒");
        assert_eq!(merged[0].min_x, 100);
        assert_eq!(merged[0].max_x, 400);
        assert_eq!(merged[0].min_y, 50);
        assert_eq!(merged[0].max_y, 205);
        assert_eq!(merged[0].highlight, Some("yellow".into()));
    }

    #[test]
    fn test_merge_does_not_swallow_across_unhighlighted_lines() {
        // 回归：段落间被未高亮内容（如标题行）隔开时，垂直间隙远大于行框高度，
        // 不得因累计合并框已变高（max_h 增长）而把下方内容吞进同一区域。
        let boxes = vec![
            BoundingBox::with_highlight(100, 50, 400, 70, "yellow"),
            BoundingBox::with_highlight(100, 95, 400, 115, "yellow"),
            BoundingBox::with_highlight(100, 140, 400, 160, "yellow"),
            BoundingBox::with_highlight(100, 185, 400, 205, "yellow"),
            // 与上一框间隙 109px（跨过一行未高亮文字），水平部分重叠
            BoundingBox::with_highlight(150, 314, 350, 334, "yellow"),
        ];

        let merged = merge_close_boxes(boxes);
        assert_eq!(merged.len(), 2, "间隔 109px 的同色高亮框不应合并");
        assert_eq!(merged[0].max_y, 205);
        assert_eq!(merged[1].min_y, 314);
    }

    // ---- 换行签名合并（merge_wrap_line_boxes）----
    // 复现几何（200DPI 真实 Word 链路实测）：句子从行中开始、下一行行首附近结束，
    // 行尾条纹 (1315,1592)-(1403,1629) 与行首条纹 (250,1629)-(979,1666)
    // 水平零重叠，规则 3 判不合并 → 一句话被上下切成两个区域。
    // 签名=上行条纹是「行尾」（同行右侧无字符）、下行条纹是「行首」（同行左侧无字符）。

    /// 构造一个字符对象：占据 [x, x+w) × [y, y+h)
    fn ch_at(x: f32, y: f32, w: f32, h: f32) -> ExtractedChar {
        ExtractedChar {
            ch: '字',
            min_x: x,
            min_y: y,
            max_x: x + w,
            max_y: y + h,
            font_size_pt: 10.5,
            glyph_h_pt: 10.5, tight_min_y: 0.0, tight_max_y: 0.0,
        }
    }

    /// 己场景的字符流：行1 = 前缀(250..1310) + 句尾高亮(1315..1403)；
    /// 行2 = 句首高亮(250..979) + 行2 后续正文(984..1390)
    fn wrap_scene_chars() -> Vec<ExtractedChar> {
        let mut chars = Vec::new();
        // 行 1 前缀（未高亮）：x 250..1310
        for i in 0..36 {
            chars.push(ch_at(250.0 + i as f32 * 29.4, 1592.0, 29.0, 37.0));
        }
        // 行 1 句尾（高亮）：1315..1403
        for i in 0..3 {
            chars.push(ch_at(1315.0 + i as f32 * 29.4, 1592.0, 29.0, 37.0));
        }
        // 行 2 句首（高亮）：250..979
        for i in 0..25 {
            chars.push(ch_at(250.0 + i as f32 * 29.4, 1629.0, 29.0, 37.0));
        }
        // 行 2 后续未高亮正文：984..1390
        for i in 0..14 {
            chars.push(ch_at(984.0 + i as f32 * 29.4, 1629.0, 29.0, 37.0));
        }
        chars
    }

    #[test]
    fn wrap_tail_and_head_merge_into_one() {
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &wrap_scene_chars());
        assert_eq!(merged.len(), 1, "行尾条纹+行首条纹应按换行签名合并为 1 个框");
        assert_eq!((merged[0].min_x, merged[0].max_x), (250, 1403));
        assert_eq!((merged[0].min_y, merged[0].max_y), (1592, 1666));
    }

    #[test]
    fn wrap_merge_survives_reversed_input_order() {
        let boxes = vec![
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &wrap_scene_chars());
        assert_eq!(merged.len(), 1, "输入顺序不应影响换行签名合并");
    }

    #[test]
    fn wrap_merge_respects_color() {
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "blue"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &wrap_scene_chars());
        assert_eq!(merged.len(), 2, "不同颜色的行尾/行首条纹不得合并");
    }

    #[test]
    fn wrap_merge_rejects_large_vertical_gap() {
        // 行首条纹下移 200px（中间隔了未高亮内容），不构成同句换行
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1830, 979, 1867, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &wrap_scene_chars());
        assert_eq!(merged.len(), 2, "垂直间隙过大不得按换行签名合并");
    }

    #[test]
    fn wrap_merge_requires_tail_at_line_end() {
        // 行 1 高亮条纹右侧还有正文（1410..1490），说明句子没写到行尾，不是换行
        let mut chars = wrap_scene_chars();
        chars.push(ch_at(1410.0, 1592.0, 29.0, 37.0));
        chars.push(ch_at(1440.0, 1592.0, 29.0, 37.0));
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &chars);
        assert_eq!(merged.len(), 2, "条纹不在行尾时不得合并");
    }

    #[test]
    fn wrap_merge_with_empty_chars_keeps_boxes() {
        // 无字符流时行尾/行首判定空真，必须整体退化为不合并（防调用方漏守卫）
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &[]);
        assert_eq!(merged.len(), 2, "空字符流不得合并");
    }

    #[test]
    fn wrap_merge_allows_touching_stripes() {
        // 相邻行条纹常在边界 1px 相触（gap_y 为负），应正常合并
        let mut chars = wrap_scene_chars();
        for c in chars.iter_mut() {
            if c.min_y == 1629.0 {
                c.min_y = 1628.0;
                c.max_y = 1665.0;
            }
        }
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1628, 979, 1665, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &chars);
        assert_eq!(merged.len(), 1, "1px 相触的换行对应合并");
    }

    #[test]
    fn wrap_merge_tolerates_char_within_tol_right_of_tail() {
        // 行尾紧邻的窄字符（如一个空格，落在半个框高容差内）不应阻断合并
        let mut chars = wrap_scene_chars();
        chars.push(ch_at(1405.0, 1592.0, 14.0, 37.0)); // 距条纹右缘 2px 的窄字符
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &chars);
        assert_eq!(merged.len(), 1, "容差内的紧邻字符不阻断换行合并");
    }

    #[test]
    fn wrap_merge_does_not_chain_through_unrelated_blob_above() {
        // 回归（集成实测踩坑）：上方无关多行大框与下方换行对间隙 108px，若允许
        // 联合框继续参与配对，其高度会让间隙阈值（1.5×较小框高）失真而整块吞并；
        // 单趟原始框配对必须保持 3 框独立
        let mut chars = wrap_scene_chars();
        // 上方 blob 两行字符（y 1400..1484，右缘同 1403）
        for i in 0..38 {
            chars.push(ch_at(250.0 + i as f32 * 29.4, 1400.0, 29.0, 37.0));
        }
        for i in 0..38 {
            chars.push(ch_at(250.0 + i as f32 * 29.4, 1447.0, 29.0, 37.0));
        }
        let boxes = vec![
            BoundingBox::with_highlight(250, 1400, 1403, 1484, "green"),
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &chars);
        assert_eq!(merged.len(), 2, "blob 独立 + 换行对合并 = 2 框，不得链式吞并");
        let wrap = merged.iter().find(|b| b.min_y == 1592).expect("换行对应独立存在");
        assert_eq!((wrap.min_y, wrap.max_y), (1592, 1666));
        let blob = merged.iter().find(|b| b.min_y == 1400).expect("上方 blob 应保持独立");
        assert_eq!((blob.min_y, blob.max_y), (1400, 1484));
    }

    #[test]
    fn wrap_merge_requires_head_at_line_start() {
        // 行 2 高亮条纹左侧还有正文（180..245），说明句子不是从行首开始
        let mut chars = wrap_scene_chars();
        chars.push(ch_at(180.0, 1629.0, 29.0, 37.0));
        chars.push(ch_at(210.0, 1629.0, 29.0, 37.0));
        let boxes = vec![
            BoundingBox::with_highlight(1315, 1592, 1403, 1629, "green"),
            BoundingBox::with_highlight(250, 1629, 979, 1666, "green"),
        ];
        let merged = merge_wrap_line_boxes(boxes, &chars);
        assert_eq!(merged.len(), 2, "条纹不在行首时不得合并");
    }

    #[test]
    fn test_extract_multiline_line_spacing_and_indent() {
        let scale = 1.0;
        let font_size = 30.0;
        // Line 1 (首行缩进 60px = 2em, y 中心 50): "第一行"
        // Line 2 (无缩进, y 中心 90): "第二行"
        // Line 3 (无缩进, y 中心 130): "第三行"
        // Line pitch = 40, detected line spacing = 40 - 30 = 10
        let chars = vec![
            ExtractedChar {
                ch: '第',
                min_x: 120.0,
                min_y: 35.0,
                max_x: 150.0,
                max_y: 65.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '一',
                min_x: 155.0,
                min_y: 35.0,
                max_x: 185.0,
                max_y: 65.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '行',
                min_x: 190.0,
                min_y: 35.0,
                max_x: 220.0,
                max_y: 65.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '第',
                min_x: 60.0,
                min_y: 75.0,
                max_x: 90.0,
                max_y: 105.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '二',
                min_x: 95.0,
                min_y: 75.0,
                max_x: 125.0,
                max_y: 105.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '行',
                min_x: 130.0,
                min_y: 75.0,
                max_x: 160.0,
                max_y: 105.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '第',
                min_x: 60.0,
                min_y: 115.0,
                max_x: 90.0,
                max_y: 145.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '三',
                min_x: 95.0,
                min_y: 115.0,
                max_x: 125.0,
                max_y: 145.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '行',
                min_x: 130.0,
                min_y: 115.0,
                max_x: 160.0,
                max_y: 145.0,
                font_size_pt: font_size,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];

        let b = BoundingBox::new(50, 30, 250, 150);
        let (text, fs, ls, indent) = extract_text_and_font_size_for_box(&chars, &b, scale);
        assert_eq!(text, "第一行\n第二行\n第三行");
        assert_eq!(fs, 30);
        assert!((ls - 10.0).abs() < 1e-3);
        assert_eq!(indent, 2.0);
    }

    #[test]
    fn test_combine_page_regions() {
        let scale = 200.0 / 72.0;
        let highlight_boxes = vec![
            BoundingBox::with_highlight(50, 100, 250, 140, "yellow"),
            BoundingBox::with_highlight(300, 500, 400, 530, "cyan"),
        ];

        let tag_regions = vec![
            TextRegion {
                x: 60,
                y: 105,
                w: 80,
                h: 20,
                text: "请签名".to_string(),
                page: 1,
                font_size: 28,
                ..TextRegion::default()
            },
            TextRegion {
                x: 100,
                y: 300,
                w: 120,
                h: 25,
                text: "独立标签".to_string(),
                page: 1,
                font_size: 24,
                ..TextRegion::default()
            },
        ];

        // 字符层中包含 (50, 100) 区域内的文字
        let page_chars = vec![
            ExtractedChar {
                ch: '请',
                min_x: 60.0,
                min_y: 105.0,
                max_x: 80.0,
                max_y: 125.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '签',
                min_x: 85.0,
                min_y: 105.0,
                max_x: 105.0,
                max_y: 125.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '名',
                min_x: 110.0,
                min_y: 105.0,
                max_x: 130.0,
                max_y: 125.0,
                font_size_pt: 12.0,
                glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];

        let combined = combine_page_regions(highlight_boxes, tag_regions, &page_chars, 1, scale);
        assert_eq!(combined.len(), 3);

        // 1. (50, 100) 处与字符重叠，拥有高亮框尺寸和提取的文字及字号，分配为 Role 2
        let r1 = combined.iter().find(|r| r.x == 50 && r.y == 100).unwrap();
        assert_eq!(r1.w, 201);
        assert_eq!(r1.h, 41);
        assert_eq!(r1.text, "请签名");
        assert_eq!(r1.page, 1);
        assert_eq!(r1.font_size, (12.0 * scale).round() as i32);
        assert_eq!(r1.role_id, 2);
        assert_eq!(r1.highlight, Some("yellow".into()));

        // 2. (100, 300) 处的独立标签 (role_id 0, highlight None)
        let r2 = combined.iter().find(|r| r.x == 100 && r.y == 300).unwrap();
        assert_eq!(r2.w, 120);
        assert_eq!(r2.text, "独立标签");
        assert_eq!(r2.font_size, 24);
        assert_eq!(r2.role_id, 0);
        assert_eq!(r2.highlight, None);

        // 3. (300, 500) 处的独立高亮框（无文字），分配为 Role 3
        let r3 = combined.iter().find(|r| r.x == 300 && r.y == 500).unwrap();
        assert_eq!(r3.w, 101);
        assert_eq!(r3.text, "");
        assert_eq!(r3.role_id, 3);
        assert_eq!(r3.highlight, Some("cyan".into()));
    }

    #[test]
    fn extract_pdf_page_tags_excludes_table_cells() {
        // 字符流中有一个 {{姓名}} 标签；排除矩形覆盖它 → 不生成区域，但仍擦除标签框
        let chars = vec![
            ExtractedChar { ch: '{', min_x: 100.0, min_y: 50.0, max_x: 106.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '{', min_x: 106.0, min_y: 50.0, max_x: 112.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '姓', min_x: 112.0, min_y: 50.0, max_x: 122.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '名', min_x: 122.0, min_y: 50.0, max_x: 132.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '}', min_x: 132.0, min_y: 50.0, max_x: 138.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '}', min_x: 138.0, min_y: 50.0, max_x: 144.0, max_y: 70.0, font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0 },
        ];
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        // 预涂黑标签区域，验证被单元格矩形覆盖时仍会擦除（模板字符不能残留底图）
        for y in 48..72 {
            for x in 98..146 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let exclude = [crate::core::docx_tables::RectPx { x: 90, y: 40, w: 70, h: 40 }];
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &exclude);
        assert!(regions.is_empty());
        assert_eq!(img.get_pixel(120, 60), &image::Rgb([255, 255, 255]), "标签框应被擦除");

        // 重叠但中心不在矩形内（标签框比单元格正文包围盒宽，如 {{打印:xxx}} 格）：
        // 同样接管——擦除且不生成区域
        let mut img2 = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        let overlap_only = [crate::core::docx_tables::RectPx { x: 135, y: 40, w: 70, h: 40 }];
        let regions_overlap =
            extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img2, &overlap_only);
        assert!(regions_overlap.is_empty(), "重叠即接管，不应生成重复区域");

        // 不排除时能识别到（对照组）
        let mut img3 = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        let regions3 = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img3, &[]);
        assert_eq!(regions3.len(), 1);
        assert_eq!(regions3[0].text, "姓名");
    }

    #[test]
    fn pdf_to_images_renders_all_pages() {
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("two_page.pdf");
        {
            use printpdf::PdfDocument;
            let mut doc = PdfDocument::new("handwrite-sim-test");
            let empty_ops: Vec<printpdf::Op> = Vec::new();
            doc.with_pages(vec![
                printpdf::PdfPage::new(
                    printpdf::Mm(210.0),
                    printpdf::Mm(297.0),
                    empty_ops.clone(),
                ),
                printpdf::PdfPage::new(printpdf::Mm(210.0), printpdf::Mm(297.0), empty_ops),
            ]);
            let mut warnings = Vec::new();
            let bytes = doc.save(&printpdf::PdfSaveOptions::default(), &mut warnings);
            std::fs::write(&pdf_path, bytes).unwrap();
        }
        let out_dir = dir.path().join("pages");
        match pdf_to_images_with_regions(&pdf_path, &out_dir, 100) {
            Ok((paths, regions)) => {
                assert_eq!(paths.len(), 2, "两页 PDF 应输出两张 PNG");
                for p in &paths {
                    assert!(p.is_file(), "{} 应存在", p.display());
                    let img = image::open(p).unwrap();
                    assert!(
                        (img.width(), img.height()).0 > 500 && (img.width(), img.height()).1 > 700,
                        "页面尺寸异常：{:?}",
                        (img.width(), img.height())
                    );
                }
                // 空白测试 PDF 没有高亮与标签
                assert!(regions.is_empty());

                // 测试纯底图模式 (extract_regions = false)
                let out_dir_pure = dir.path().join("pages_pure");
                if let Ok((paths_pure, regions_pure)) = pdf_to_images_opt(&pdf_path, &out_dir_pure, 100, false) {
                    assert_eq!(paths_pure.len(), 2);
                    assert!(regions_pure.is_empty(), "纯底图模式不应提取任何区域");
                }
            }
            Err(DocRenderError::PdfiumUnavailable(_)) => {
                eprintln!("跳过：未找到 pdfium.dll");
            }
            Err(e) => panic!("PDF 栅格化意外失败：{e}"),
        }
    }

    #[test]
    fn docx_conversion_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake.docx");
        std::fs::write(&fake, b"not a real docx").unwrap();
        match docx_to_pdf(&fake, dir.path()) {
            Ok(path) => assert!(path.is_file(), "成功时 PDF 应存在：{}", path.display()),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }

    #[test]
    fn erase_char_boxes_keeps_table_lines() {
        // 300x200 白图；x=150 处竖直黑色表格线；(60..100) 区域有文字字形
        let mut img = image::RgbImage::from_pixel(300, 200, image::Rgb([255, 255, 255]));
        for y in 20..180 {
            img.put_pixel(150, y, image::Rgb([0, 0, 0]));
        }
        for y in 60..80 {
            for x in 60..100 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let chars = [ExtractedChar {
            ch: '字',
            min_x: 60.0,
            min_y: 60.0,
            max_x: 100.0,
            max_y: 80.0,
            font_size_pt: 12.0,
            glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
        }];
        erase_char_boxes(&mut img, &chars, &[0], 2);
        // 字形区域被擦白
        assert_eq!(img.get_pixel(80, 70), &image::Rgb([255, 255, 255]));
        // 表格线保留
        assert_eq!(img.get_pixel(150, 70), &image::Rgb([0, 0, 0]));
    }

    #[test]
    fn rect_contains_box_checks_containment() {
        use crate::core::docx_tables;
        let r = docx_tables::RectPx { x: 10, y: 10, w: 100, h: 100 };
        assert!(rect_contains_box(&r, &BoundingBox::new(20, 20, 60, 60)));
        assert!(!rect_contains_box(&r, &BoundingBox::new(5, 20, 60, 60))); // 越出左界
        assert!(!rect_contains_box(&r, &BoundingBox::new(20, 20, 120, 60))); // 越出右界
    }

    #[test]
    fn process_tables_builds_regions_and_erases() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>姓名</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:rPr><w:highlight w:val="yellow"/></w:rPr><w:t>张三</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let chars = vec![
            ExtractedChar { ch: '姓', min_x: 100.0, min_y: 100.0, max_x: 120.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '名', min_x: 120.0, min_y: 100.0, max_x: 140.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '张', min_x: 300.0, min_y: 100.0, max_x: 320.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '三', min_x: 320.0, min_y: 100.0, max_x: 340.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        // 印上"张三"字形（模拟底图上的印刷字）
        for y in 100..120usize {
            for x in 300..340usize {
                img.put_pixel(x as u32, y as u32, image::Rgb([0, 0, 0]));
            }
        }
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        assert_eq!(result.next_start_element, 1, "2/2 定位完成 → 表格消费，流起点越过表格");
        assert_eq!(result.regions.len(), 2);
        let r0 = &result.regions[0];
        assert_eq!(r0.text, "姓名");
        assert_eq!(r0.table_index, Some(1));
        assert_eq!(r0.page, 1);
        assert!(r0.font_size > 0);
        let r1 = &result.regions[1];
        assert_eq!(r1.text, "张三");
        assert_eq!(r1.highlight.as_deref(), Some("yellow"));
        assert_eq!(r1.role_id, 2);
        // 擦除后底图上的"张三"字形消失
        assert_eq!(img.get_pixel(310, 110), &image::Rgb([255, 255, 255]));
        // 排除矩形与外包围：每格一条推断矩形 + 一条锚定区域矩形（供标签排重）
        assert_eq!(result.cell_rects.len(), 4);
        assert_eq!(result.outer_rects.len(), 1);
    }

    #[test]
    fn process_tables_skips_gray_and_continue_cells() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>合并</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p><w:r><w:t> </w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let chars = vec![
            ExtractedChar { ch: '合', min_x: 100.0, min_y: 100.0, max_x: 120.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
            ExtractedChar { ch: '并', min_x: 120.0, min_y: 100.0, max_x: 140.0, max_y: 120.0, font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0 },
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        // 仅起始格生成区域；续行格跳过
        assert_eq!(result.regions.len(), 1);
        assert_eq!(result.regions[0].text, "合并");
    }

    #[test]
    fn process_tables_unlocated_table_yields_no_regions() {
        // 表格不在本页（0 格定位）：不生成区域、不擦除、不推断矩形；
        // 流起点仍指向表格元素（下一页可继续定位）——这是用户跨页 bug 的
        // doc_render 侧门禁：located_on_page=false 的表必须整表跳过。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>第一页正文</w:t></w:r></w:p><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲格</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>乙格</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        // 本页字符流只有正文（表格字符全都不在）
        let chars: Vec<ExtractedChar> = "第一页正文"
            .chars()
            .enumerate()
            .map(|(i, c)| ExtractedChar {
                ch: c,
                min_x: 10.0 + i as f32 * 12.0,
                min_y: 100.0,
                max_x: 20.0 + i as f32 * 12.0,
                max_y: 120.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0,
            })
            .collect();
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        assert!(result.regions.is_empty(), "未定位表不得生成区域");
        assert!(result.cell_rects.is_empty());
        assert!(result.outer_rects.is_empty());
        assert_eq!(result.next_start_element, 1, "流起点指向表格元素（下标 1），下一页重走");
    }

    #[test]
    fn erase_char_boxes_uses_tight_vertical_span() {
        // loose 纵向 60..140（行高），字形实际 85..115；上下各有一条表格线。
        // 按 loose 擦会同时抹掉 y=80/120 的线；按 tight 应只擦字形。
        let mut img = image::RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        for x in 40..160 {
            img.put_pixel(x, 80, image::Rgb([0, 0, 0]));
            img.put_pixel(x, 120, image::Rgb([0, 0, 0]));
        }
        for y in 85..115 {
            for x in 60..100 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let chars = [ExtractedChar {
            ch: '字',
            min_x: 60.0,
            min_y: 60.0,
            max_x: 100.0,
            max_y: 140.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: 85.0,
            tight_max_y: 115.0,
        }];
        erase_char_boxes(&mut img, &chars, &[0], 2);
        assert_eq!(img.get_pixel(80, 100), &image::Rgb([255, 255, 255]), "字形应擦净");
        assert_eq!(img.get_pixel(80, 80), &image::Rgb([0, 0, 0]), "上边框线应保留");
        assert_eq!(img.get_pixel(80, 120), &image::Rgb([0, 0, 0]), "下边框线应保留");
    }

    #[test]
    fn erase_char_boxes_clamped_y_limits_loose_span() {
        // 异常字体矩阵：loose 纵向 0..300、tight 缺失；钳到 (52, 68) 后只擦
        // 52..67，横向仍按 loose + 2px pad，钳位外的表格线/像素保留。
        let mut img = image::RgbImage::from_pixel(200, 320, image::Rgb([255, 255, 255]));
        for x in 40..160 {
            img.put_pixel(x, 45, image::Rgb([0, 0, 0]));
            img.put_pixel(x, 75, image::Rgb([0, 0, 0]));
        }
        for y in 0..320 {
            for x in 100..120 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let chars = [ExtractedChar {
            ch: '{',
            min_x: 106.0,
            min_y: 0.0,
            max_x: 112.0,
            max_y: 300.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: 0.0,
            tight_max_y: 0.0,
        }];
        assert_eq!(chars[0].ink_v_span(), (0.0, 300.0), "无 tight 时必须回退 loose");
        erase_char_boxes_clamped_y(&mut img, &chars, &[0], 2, (52.0, 68.0));
        assert_eq!(img.get_pixel(110, 52), &image::Rgb([255, 255, 255]), "钳位带首行应擦净");
        assert_eq!(img.get_pixel(110, 67), &image::Rgb([255, 255, 255]), "钳位带末行应擦净");
        assert_eq!(img.get_pixel(110, 51), &image::Rgb([0, 0, 0]), "钳位上界外 1px 不擦");
        assert_eq!(img.get_pixel(110, 45), &image::Rgb([0, 0, 0]), "上表格线应保留");
        assert_eq!(img.get_pixel(110, 75), &image::Rgb([0, 0, 0]), "下表格线应保留");
        assert_eq!(img.get_pixel(103, 60), &image::Rgb([0, 0, 0]), "横向 pad 外不擦");
        assert_eq!(img.get_pixel(114, 60), &image::Rgb([255, 255, 255]), "横向 pad 内含末列");
        assert_eq!(img.get_pixel(115, 60), &image::Rgb([0, 0, 0]), "横向 pad 外 1px 不擦");
        // 钳位后为空区间时跳过（不 panic、不擦）
        erase_char_boxes_clamped_y(&mut img, &chars, &[0], 2, (100.0, 100.0));
        assert_eq!(img.get_pixel(110, 100), &image::Rgb([0, 0, 0]), "空钳位区间应跳过");
    }

    #[test]
    fn extract_pdf_page_tags_uses_tight_and_filters_outlier() {
        // `{{姓名}}`；第二个 `{` 的 loose 纵向被异常字体矩阵撑到 0..300，
        // tight 缺失（0）→ 回退 loose，必须被中位数 2 倍规则剔除。
        // 正常字 tight 纵向 52..68；标签区域矩形应回到 52..68，不碰 45/75 的线；
        // 该畸形字的逐字形擦除同样钳到 52..68（否则回退 loose 会擦出全高白带）。
        let chars = vec![
            ExtractedChar {
                ch: '{',
                min_x: 100.0,
                min_y: 50.0,
                max_x: 106.0,
                max_y: 70.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0,
                tight_min_y: 52.0,
                tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '{',
                min_x: 106.0,
                min_y: 0.0,
                max_x: 112.0,
                max_y: 300.0,
                font_size_pt: 10.5,
                glyph_h_pt: 0.0,
                tight_min_y: 0.0,
                tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '姓',
                min_x: 112.0,
                min_y: 50.0,
                max_x: 122.0,
                max_y: 70.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0,
                tight_min_y: 52.0,
                tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '名',
                min_x: 122.0,
                min_y: 50.0,
                max_x: 132.0,
                max_y: 70.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0,
                tight_min_y: 52.0,
                tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '}',
                min_x: 132.0,
                min_y: 50.0,
                max_x: 138.0,
                max_y: 70.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0,
                tight_min_y: 52.0,
                tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '}',
                min_x: 138.0,
                min_y: 50.0,
                max_x: 144.0,
                max_y: 70.0,
                font_size_pt: 10.5,
                glyph_h_pt: 10.0,
                tight_min_y: 52.0,
                tight_max_y: 68.0,
            },
        ];
        // 防止润色/重构时把 outlier 改掉而测试失效：显式确认它就是 300 高。
        assert_eq!(chars[1].ink_v_span(), (0.0, 300.0));

        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        for x in 90..150 {
            img.put_pixel(x, 45, image::Rgb([0, 0, 0]));
            img.put_pixel(x, 75, image::Rgb([0, 0, 0]));
        }
        for y in 50..70 {
            for x in 100..144 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &[]);
        assert_eq!(regions.len(), 1);
        // 正常字 tight 52..68 → 区域 y=52；h 取 max(tight 16, 字号 28 + 6) = 34，
        // 保证按字号渲染的手写标签不被裁（按 loose 会是 0..300）。
        assert_eq!((regions[0].y, regions[0].h), (52, 34));
        assert_eq!(img.get_pixel(120, 60), &image::Rgb([255, 255, 255]), "标签字应擦净");
        assert_eq!(img.get_pixel(100, 45), &image::Rgb([0, 0, 0]), "上表格线应保留");
        assert_eq!(img.get_pixel(100, 75), &image::Rgb([0, 0, 0]), "下表格线应保留");
        // 无 tight 的离群字（x 106..112，loose 0..300）纵向钳到区域矩形 52..68：
        // 未钳位的逐字形实现会按 loose 擦出 x 104..114 的全高白带，把 (110,45)
        // 与 (110,75) 处的表格线切断；钳位后这两处必须仍是黑线。
        assert_eq!(img.get_pixel(110, 60), &image::Rgb([255, 255, 255]), "离群字应擦净");
        assert_eq!(img.get_pixel(110, 45), &image::Rgb([0, 0, 0]), "离群字不得擦断上表格线");
        assert_eq!(img.get_pixel(110, 75), &image::Rgb([0, 0, 0]), "离群字不得擦断下表格线");
    }

    #[test]
    fn extract_pdf_page_tags_erases_outlier_glyph_per_char() {
        // `{{大姓名}}`：`大` 的字号异常（tight 高 56 = 其余字 16 的 3.5 倍）。
        // 中位数 2 倍规则只用于区域矩形（仍是 y=52、h=16），擦除改为逐字形后
        // 该字形必须按自身 tight 40..96 擦净——旧整框实现只擦 52..68，
        // 40..52 与 68..96 的字形会残留在底图上。
        let mk = |ch: char, x0: f32, x1: f32, t0: f32, t1: f32| ExtractedChar {
            ch,
            min_x: x0,
            min_y: 50.0,
            max_x: x1,
            max_y: 70.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: t0,
            tight_max_y: t1,
        };
        let chars = vec![
            mk('{', 100.0, 106.0, 52.0, 68.0),
            mk('{', 106.0, 112.0, 52.0, 68.0),
            mk('大', 112.0, 132.0, 40.0, 96.0),
            mk('姓', 132.0, 142.0, 52.0, 68.0),
            mk('名', 142.0, 152.0, 52.0, 68.0),
            mk('}', 152.0, 158.0, 52.0, 68.0),
            mk('}', 158.0, 164.0, 52.0, 68.0),
        ];
        // 防止润色时把离群值改小导致测试失效：它必须 > 2× 中位数（32）
        assert_eq!(chars[2].ink_v_span(), (40.0, 96.0));
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        // 标签上下的表格线（40..96 与 52..68 之外）
        for x in 90..170 {
            img.put_pixel(x, 30, image::Rgb([0, 0, 0]));
            img.put_pixel(x, 105, image::Rgb([0, 0, 0]));
        }
        // 正常字形的行带
        for y in 52..68 {
            for x in 100..164 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        // 离群字形比整行更高：旧整框擦除碰不到 y<52 与 y>=68 的部分
        for y in 40..96 {
            for x in 112..132 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &[]);
        assert_eq!(regions.len(), 1);
        // 区域纵向仍按中位数口径（离群值被过滤，不是 40..96）：y=52；
        // 高度取 max(tight 16, 字号 28 + 6) = 34，避免按字号渲染的手写被裁。
        assert_eq!(
            (regions[0].x, regions[0].y, regions[0].w, regions[0].h),
            (100, 52, 64, 34)
        );
        assert_eq!(img.get_pixel(102, 60), &image::Rgb([255, 255, 255]), "正常标签字应擦净");
        assert_eq!(img.get_pixel(120, 60), &image::Rgb([255, 255, 255]), "离群字形主体应擦净");
        // 旧实现（整框擦 52..68）会在这两处留下黑色字形残片
        assert_eq!(img.get_pixel(120, 44), &image::Rgb([255, 255, 255]), "离群字形上缘应擦净");
        assert_eq!(img.get_pixel(120, 90), &image::Rgb([255, 255, 255]), "离群字形下缘应擦净");
        assert_eq!(img.get_pixel(95, 30), &image::Rgb([0, 0, 0]), "上表格线应保留");
        assert_eq!(img.get_pixel(95, 105), &image::Rgb([0, 0, 0]), "下表格线应保留");
    }

    #[test]
    fn extract_pdf_page_tags_cross_cell_fake_tag_erases_glyphs_only() {
        // 畸形文本层顺序：`{{` 在左格、`}}` 在右格，中间隔着表格竖线与别的字形。
        // 旧整框擦除（bbox 横向并集 100..212，±2px pad）会连 x=150 的竖线和
        // x=160..180 的无关字形一起抹掉；逐字形擦除只清 4 个标签字形。
        let mk = |ch: char, x0: f32| ExtractedChar {
            ch,
            min_x: x0,
            min_y: 50.0,
            max_x: x0 + 6.0,
            max_y: 70.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: 52.0,
            tight_max_y: 68.0,
        };
        let chars = vec![mk('{', 100.0), mk('{', 106.0), mk('}', 200.0), mk('}', 206.0)];
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        // 两格之间的竖直表格边框，跨越标签行
        for y in 20..110 {
            img.put_pixel(150, y, image::Rgb([0, 0, 0]));
        }
        // 竖线右侧的无关字形（不属于标签）
        for y in 52..68 {
            for x in 160..180 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        // 两个标签字形本身
        for y in 52..68 {
            for x in 100..112 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
            for x in 200..212 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        // 两个单元格各由一个排除矩形代表（真实场景来自表格单元格路径）：
        // bbox 100..212 与左格相交 → overlaps_cell，不生成跨两格的区域。
        let cells = [
            crate::core::docx_tables::RectPx { x: 90, y: 40, w: 70, h: 40 },
            crate::core::docx_tables::RectPx { x: 190, y: 40, w: 70, h: 40 },
        ];
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &cells);
        assert!(regions.is_empty(), "跨格假标签由单元格接管，不应生成区域");
        assert_eq!(img.get_pixel(105, 60), &image::Rgb([255, 255, 255]), "左格标签字形应擦净");
        assert_eq!(img.get_pixel(203, 60), &image::Rgb([255, 255, 255]), "右格标签字形应擦净");
        // 旧实现（整框擦 98..214）会把下面两处也涂白
        assert_eq!(img.get_pixel(150, 60), &image::Rgb([0, 0, 0]), "两格之间的竖线应保留");
        assert_eq!(img.get_pixel(170, 60), &image::Rgb([0, 0, 0]), "无关字形应保留");
        assert_eq!(img.get_pixel(150, 25), &image::Rgb([0, 0, 0]), "竖线标签行外部分应保留");
    }

    #[test]
    fn process_tables_located_cell_anchors_region_to_tight() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let mk = |ch: char, x: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: 100.0,
            max_x: x + 20.0,
            max_y: 140.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: 110.0,
            tight_max_y: 130.0,
        };
        let chars = vec![mk('甲', 100.0), mk('乙', 120.0), mk('丙', 300.0), mk('丁', 320.0)];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let r = result.regions.iter().find(|r| r.text == "甲乙").unwrap();
        // rect = loose 并集(100..140,100..140) pad2 → x=98,w=44；
        // 横向仍外扩 6 → x=92,w=56；纵向 tight 110..130 → y=104,h=32；
        // 字号 resolve = min(10.5pt×200/72=29, glyph 10pt×200/72=28) = 28 →
        // 区域下限 font_size+6 = 34（纵向只向下扩），宽度 56 已够。
        assert_eq!((r.x, r.y, r.w, r.h), (92, 104, 56, 34));
    }

    #[test]
    fn process_tables_unlocated_cell_erases_offset_glyph() {
        // 表头「备注」居中（列带 300..340），正文「丙」左对齐（真实字形 200..220）。
        // 推断矩形会把「丙」放到列中间（x≈303），按中心点判据擦不到 200..220；
        // 文本锚定应找到真实字形、擦除并把区域锚到 200..220。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>备注</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>丙</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let mk = |ch: char, x: f32, y: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: y,
            max_x: x + 20.0,
            max_y: y + 20.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: y + 5.0,
            tight_max_y: y + 15.0,
        };
        let chars = vec![
            mk('甲', 100.0, 100.0),
            mk('乙', 120.0, 100.0),
            mk('备', 300.0, 100.0),
            mk('注', 320.0, 100.0),
            mk('丙', 100.0, 200.0),
            mk('丁', 120.0, 200.0),
            // 单字格：真实字形左对齐在 200..220，但列带来自表头 300..340。
            mk('丙', 200.0, 200.0),
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        // 在「丙」真实字形处涂黑，模拟底图印刷字。
        for y in 205..215 {
            for x in 200..220 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let r = result.regions.iter().find(|r| r.text == "丙").unwrap();
        // 锚点 x=200-8、y=205-6、w=20+16、h=10+12；字号 28 → 区域下限
        // w=38（左对齐只向右扩）、h=34（只向下扩），保证手写字不被裁切。
        assert_eq!((r.x, r.y, r.w, r.h), (192, 199, 38, 34));
        assert!(r.font_size > 0, "文本锚定后应能校准字号");
        assert_eq!(img.get_pixel(210, 210), &image::Rgb([255, 255, 255]), "偏移的印刷字应被擦除");
    }

    #[test]
    fn process_tables_digit_cell_region_meets_font_size_min() {
        // 数字单字格：字形 advance 14px、tight 高度 18px（≈0.6 字号），
        // 按字形 bbox 锚定后区域只有 30x30，装不下 font_size=29 的手写字。
        // 表头「备注」居中提供列带（x≈301），正文数字左对齐在 x=200（列带偏移），
        // 文本反查负责擦除并锚定真实字形。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>备注</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:rPr><w:sz w:val="21"/></w:rPr><w:t>1</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        // CJK 字：loose 行高 40、tight 20（≈字号 28）
        let cjk = |ch: char, x: f32, y: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: y,
            max_x: x + 20.0,
            max_y: y + 40.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: y + 10.0,
            tight_max_y: y + 30.0,
        };
        // 数字：advance 14px、tight 高度 18px
        let digit = ExtractedChar {
            ch: '1',
            min_x: 200.0,
            min_y: 200.0,
            max_x: 214.0,
            max_y: 240.0,
            font_size_pt: 10.5,
            glyph_h_pt: 0.0,
            tight_min_y: 212.0,
            tight_max_y: 230.0,
        };
        let chars = vec![
            cjk('甲', 100.0, 100.0),
            cjk('乙', 120.0, 100.0),
            cjk('备', 300.0, 100.0),
            cjk('注', 320.0, 100.0),
            cjk('丙', 100.0, 200.0),
            cjk('丁', 120.0, 200.0),
            digit,
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        // 底图印刷数字「1」
        for y in 212..230 {
            for x in 200..214 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let r = result.regions.iter().find(|r| r.text == "1").unwrap();
        // 数字格字号取 run 的 w:sz=21 → 10.5pt × 200/72 ≈ 29px。
        assert_eq!(r.font_size, 29, "应回退到单元格声明的字号");
        // 锚点 x=200-8、y=212-6、w=14+16=30、h=18+12=30。
        assert_eq!((r.x, r.y), (192, 206), "区域应锚到真实字形而非列带中心");
        assert!(
            r.w >= r.font_size + 10,
            "横向应补到字号下限：w={} < font_size+10={}",
            r.w,
            r.font_size + 10
        );
        assert!(
            r.h >= r.font_size + 6,
            "纵向应补到字号下限：h={} < font_size+6={}",
            r.h,
            r.font_size + 6
        );
        assert_eq!(
            (r.w, r.h),
            (39, 35),
            "单字格区域应放宽到 字号+10 × 字号+6（左对齐向右/向下扩）"
        );
        assert_eq!(
            img.get_pixel(207, 220),
            &image::Rgb([255, 255, 255]),
            "单字格印刷数字应被擦除"
        );
    }

    #[test]
    fn process_tables_abnormal_font_size_does_not_blow_up_region() {
        // 异常字体矩阵防御：pdfium 把字号报到 200pt（200dpi ≈ 556px），
        // 而单元格字形只有 20px 高。该字号不可信 → 不参与区域下限、也不污染
        // 同行/整表中位数，最终回退到同行字号（28px），区域保持字号下限。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>备注</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>AB</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let cjk = |ch: char, x: f32, y: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: y,
            max_x: x + 20.0,
            max_y: y + 40.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: y + 10.0,
            tight_max_y: y + 30.0,
        };
        let bad = |ch: char, x: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: 100.0,
            max_x: x + 10.0,
            max_y: 140.0,
            // 异常字体矩阵：字号 200pt，字形高度只有 ~20px
            font_size_pt: 200.0,
            glyph_h_pt: 0.0,
            tight_min_y: 110.0,
            tight_max_y: 130.0,
        };
        let chars = vec![
            cjk('甲', 100.0, 100.0),
            cjk('乙', 120.0, 100.0),
            cjk('备', 300.0, 100.0),
            cjk('注', 320.0, 100.0),
            cjk('丙', 100.0, 200.0),
            cjk('丁', 120.0, 200.0),
            bad('A', 300.0),
            bad('B', 310.0),
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let r = result.regions.iter().find(|r| r.text == "AB").unwrap();
        assert_eq!(r.font_size, 28, "异常字号应被丢弃并回退到同行字号，而不是保留 556");
        // 锚定：x=300-2-6=292、w=(322-298)+12=36；纵向 tight 110..130 → y=104、h=32；
        // 字号 28 → 区域补到 38x34（不按 556 扩张）。
        assert_eq!(
            (r.x, r.y, r.w, r.h),
            (292, 104, 38, 34),
            "异常字号不应把区域扩到按字号计算的下限（556+6）"
        );
    }

    #[test]
    fn apply_min_region_size_skips_abnormal_font_on_wide_anchor() {
        // 宽而矮的锚定矩形：异常字号 556 的纵向下限 562 超过该边（30）的 3 倍，
        // 必须整体跳过——不能因为长边 400 足够大就放行。
        let mut wide = RectPx { x: 0, y: 10, w: 400, h: 30 };
        apply_min_region_size(&mut wide, 556, 1, 0);
        assert_eq!((wide.x, wide.y, wide.w, wide.h), (0, 10, 400, 30));

        // 正常字号：仍按字号下限扩（左对齐向右/向下）。
        let mut left = RectPx { x: 0, y: 10, w: 30, h: 30 };
        apply_min_region_size(&mut left, 29, 1, 0);
        assert_eq!((left.x, left.y, left.w, left.h), (0, 10, 39, 35));

        // 居中对齐：宽度向两侧均分扩张，中心不变。
        let mut centered = RectPx { x: 100, y: 10, w: 30, h: 30 };
        apply_min_region_size(&mut centered, 29, 1, 1);
        assert_eq!((centered.x, centered.w), (96, 39));

        // 右对齐：向左扩，右缘不变。
        let mut right = RectPx { x: 100, y: 10, w: 30, h: 30 };
        apply_min_region_size(&mut right, 29, 1, 2);
        assert_eq!((right.x, right.w), (91, 39));
    }

    #[test]
    fn font_size_plausible_ignores_inflated_loose() {
        // 异常字体矩阵：字形的 loose 纵向被撑到 300px，但 tight 只有 16px。
        // 判定尺度用 tight 中位数（16），不能用 loose 最大值（300）——否则
        // 556px 的假字号会落在 3×300 内被误判为可信。
        let chars = [
            ExtractedChar {
                ch: 'A', min_x: 100.0, min_y: 0.0, max_x: 120.0, max_y: 300.0,
                font_size_pt: 200.0, glyph_h_pt: 0.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: 'B', min_x: 120.0, min_y: 52.0, max_x: 140.0, max_y: 68.0,
                font_size_pt: 200.0, glyph_h_pt: 0.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
        ];
        let refs: Vec<&ExtractedChar> = chars.iter().collect();
        assert!(!font_size_plausible(&refs, 556), "556px 字号应判为不可信");
        assert!(font_size_plausible(&refs, 29), "正常字号应判为可信");
        assert!(font_size_plausible(&refs, 0), "0 表示未知，交由回退链处理");

        // 正常标点格：10.5pt≈29px，tight 只有 2px（细横线/冒号），loose 40px。
        // 不能因为 tight 小就误杀正常字号（29/2≈14.5×，在 20× 阈值内）。
        let punct = [ExtractedChar {
            ch: '-', min_x: 100.0, min_y: 0.0, max_x: 120.0, max_y: 40.0,
            font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 19.0, tight_max_y: 21.0,
        }];
        let punct_refs: Vec<&ExtractedChar> = punct.iter().collect();
        assert!(font_size_plausible(&punct_refs, 29), "正常标点格不应被判为异常字号");
        assert!(!font_size_plausible(&punct_refs, 556), "标点格的假字号仍应被拒");

        // loose 被异常矩阵撑到 300 时，loose 尺度放行 556，必须由 tight 尺度拒掉。
        let inflated = [ExtractedChar {
            ch: '-', min_x: 100.0, min_y: 0.0, max_x: 120.0, max_y: 300.0,
            font_size_pt: 10.5, glyph_h_pt: 0.0, tight_min_y: 40.0, tight_max_y: 56.0,
        }];
        let inflated_refs: Vec<&ExtractedChar> = inflated.iter().collect();
        assert!(font_size_plausible(&inflated_refs, 29));
        assert!(
            !font_size_plausible(&inflated_refs, 556),
            "loose 被撑大时 tight 尺度仍应拒掉假字号"
        );
    }

    #[test]
    fn extract_pdf_page_tags_drops_implausible_font_size() {
        // 纯 ASCII 标签 {{A}}：字体矩阵异常时 pdfium 报 200pt（≈556px），
        // 而字形 tight 只有 16px、loose 行框 40px。字号必须归零（走全局主字号），
        // 且区域纵向改用 loose 行框（40px），否则 16px 的小盒子放不下全局字号。
        let mk = |ch: char, x: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: 46.0,
            max_x: x + 8.0,
            max_y: 86.0,
            font_size_pt: 200.0,
            glyph_h_pt: 0.0,
            tight_min_y: 52.0,
            tight_max_y: 68.0,
        };
        let chars = vec![
            mk('{', 100.0),
            mk('{', 108.0),
            mk('A', 116.0),
            mk('}', 124.0),
            mk('}', 132.0),
        ];
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &[]);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].font_size, 0, "不可信的 556px 字号应被丢弃");
        assert_eq!(
            (regions[0].x, regions[0].y, regions[0].w, regions[0].h),
            (100, 46, 40, 40),
            "字号不可信时区域纵向应退回 loose 行框（供全局主字号完整渲染）"
        );
    }

    #[test]
    fn process_tables_unlocated_multi_char_cell_anchors_to_text() {
        // 2 字未定位格（字符流顺序错位导致匹配失败）：推断矩形来自居中的表头
        // （x≈301..339），真实印刷字在 x=250..290。只靠中心点判据擦不到，
        // 多字文本反查应找到真实字形、擦除并锚定。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>备注</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>张三</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let mk = |ch: char, x: f32, y: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: y,
            max_x: x + 20.0,
            max_y: y + 40.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: y + 10.0,
            tight_max_y: y + 30.0,
        };
        // 字符流顺序：甲乙 → 备注 → 张三 → 丙丁（「张三」排在「丙丁」之前，
        // 匹配器游标越过它之后，「张三」格匹配失败，只剩文本反查路径）。
        let chars = vec![
            mk('甲', 100.0, 100.0),
            mk('乙', 120.0, 100.0),
            mk('备', 300.0, 100.0),
            mk('注', 320.0, 100.0),
            mk('张', 250.0, 200.0),
            mk('三', 270.0, 200.0),
            mk('丙', 100.0, 200.0),
            mk('丁', 120.0, 200.0),
        ];
        // 前置校验：确认「张三」格真的未定位（否则本用例测不到文本反查）。
        let (page_matches, _) =
            crate::core::docx_tables::locate_tables_on_page(&stream, &views, &chars, 0);
        assert!(
            page_matches[0].row_matches[1][1].is_none(),
            "「张三」格应因字符流顺序错位而未定位"
        );
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        for y in 210..230 {
            for x in 250..290 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let r = result.regions.iter().find(|r| r.text == "张三").unwrap();
        // 锚点 x=250-8、w=40+16；y=210-6、h=20+12；字号 28 → 高度补到 34。
        assert_eq!((r.x, r.y, r.w, r.h), (242, 204, 56, 34));
        assert_eq!(r.font_size, 28, "CJK 文本反查应校准字号");
        assert_eq!(
            img.get_pixel(260, 220),
            &image::Rgb([255, 255, 255]),
            "偏移的 2 字印刷字应被擦除"
        );
    }

    #[test]
    fn process_tables_single_char_tag_cell_has_no_duplicate_tag_region() {
        // 单字标签格：单元格文本 "A"（`{{A}}` 被 strip），列带来自居中表头
        // 「备注」→ 推断矩形 x≈301，而真实印刷 `{{A}}` 在 x=250..288。
        // 锚定后的区域不在推断矩形内：若标签排重只给推断矩形，格内标签会被
        // 判为表外，额外生成一个 table_index=None 的 "A" 区域（重复手写）。
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>甲乙</w:t></w:r></w:p></w:tc><w:tc><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>备注</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>丙丁</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:rPr><w:sz w:val="21"/></w:rPr><w:t>{{A}}</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut registry = crate::core::docx_io::StyleRegistry::new();
        let stream = crate::core::docx_io::parse_body_stream_for_test(xml, &mut registry).unwrap();
        let views = crate::core::docx_tables::build_table_views(&stream);
        let cjk = |ch: char, x: f32, y: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: y,
            max_x: x + 20.0,
            max_y: y + 40.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: y + 12.0,
            tight_max_y: y + 30.0,
        };
        let glyph = |ch: char, x: f32, w: f32| ExtractedChar {
            ch,
            min_x: x,
            min_y: 200.0,
            max_x: x + w,
            max_y: 240.0,
            font_size_pt: 10.5,
            glyph_h_pt: 10.0,
            tight_min_y: 212.0,
            tight_max_y: 230.0,
        };
        let chars = vec![
            cjk('甲', 100.0, 100.0),
            cjk('乙', 120.0, 100.0),
            cjk('备', 300.0, 100.0),
            cjk('注', 320.0, 100.0),
            cjk('丙', 100.0, 200.0),
            cjk('丁', 120.0, 200.0),
            // 第二行第二格的印刷内容：{{A}}
            glyph('{', 250.0, 6.0),
            glyph('{', 256.0, 6.0),
            glyph('A', 262.0, 14.0),
            glyph('}', 276.0, 6.0),
            glyph('}', 282.0, 6.0),
        ];
        let mut img = image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]));
        for y in 212..230 {
            for x in 250..288 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let mut color_map = std::collections::HashMap::new();
        let mut next_role_id = 2u32;
        let result = process_tables_on_page(
            &stream, &views, &chars, 0, 1, 200, &mut color_map, &mut next_role_id, &mut img,
        );
        let a = result.regions.iter().find(|r| r.text == "A").unwrap();
        // 锚定到真实字形 A(262..276)：x=254、w=30→补到 39；y=206、h=30→补到 35。
        assert_eq!((a.x, a.y, a.w, a.h), (254, 206, 39, 35));
        // 标签排重：以单元格结果里的排除矩形跑标签提取，格内标签应被接管。
        let tag_regions = extract_pdf_page_tags(
            &chars,
            0,
            200,
            img.width(),
            img.height(),
            &mut img,
            &result.cell_rects,
        );
        assert!(
            tag_regions.is_empty(),
            "格内 `{{A}}` 标签不应再生成独立区域（重复手写）：{tag_regions:?}"
        );
        // 标签字符本身仍要擦净（`{{`/`}}` 不在单元格文本里，单元格路径擦不到）
        assert_eq!(img.get_pixel(252, 220), &image::Rgb([255, 255, 255]));
        assert_eq!(img.get_pixel(285, 220), &image::Rgb([255, 255, 255]));
    }

    #[test]
    fn find_cell_glyphs_rejects_cross_cell_sequence() {
        // 两个单字格相距 280px：拼出的「张三」不是同一个格子的文本，应被
        // 横向连续性闸门拒绝（否则会把两格的字形擦掉、区域跨过竖线）。
        let far = vec![
            ExtractedChar {
                ch: '张', min_x: 100.0, min_y: 100.0, max_x: 120.0, max_y: 140.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '三', min_x: 400.0, min_y: 100.0, max_x: 420.0, max_y: 140.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];
        let used = std::collections::HashSet::new();
        assert_eq!(
            find_cell_glyphs(&far, &['张', '三'], (95.0, 145.0, 80.0, 440.0), 100.0, &used),
            None,
            "跨格拼接的序列应被拒绝"
        );

        // 正常字距（间隙 4px）应命中。
        let near = vec![
            ExtractedChar {
                ch: '张', min_x: 100.0, min_y: 100.0, max_x: 120.0, max_y: 140.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '三', min_x: 124.0, min_y: 100.0, max_x: 144.0, max_y: 140.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
        ];
        assert_eq!(
            find_cell_glyphs(&near, &['张', '三'], (95.0, 145.0, 80.0, 200.0), 120.0, &used),
            Some(vec![0, 1])
        );
    }

    #[test]
    fn extract_pdf_page_tags_ignores_zero_size_linebreak_inside_tag() {
        // LibreOffice PDF 文本层会在同一视觉行的 run 边界插入零尺寸 \r\n；
        // 旧 scan_text_tags 会把标签截断，导致 {{打印:}} 前缀残留。
        let chars = vec![
            ExtractedChar {
                ch: '{', min_x: 100.0, min_y: 50.0, max_x: 106.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '{', min_x: 106.0, min_y: 50.0, max_x: 112.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '姓', min_x: 112.0, min_y: 50.0, max_x: 122.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '\r', min_x: 122.0, min_y: 60.0, max_x: 122.0, max_y: 60.0,
                font_size_pt: 0.0, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '\n', min_x: 122.0, min_y: 60.0, max_x: 122.0, max_y: 60.0,
                font_size_pt: 0.0, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '名', min_x: 122.0, min_y: 50.0, max_x: 132.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '}', min_x: 132.0, min_y: 50.0, max_x: 138.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '}', min_x: 138.0, min_y: 50.0, max_x: 144.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
        ];
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        for x in 90..150 {
            img.put_pixel(x, 45, image::Rgb([0, 0, 0]));
            img.put_pixel(x, 75, image::Rgb([0, 0, 0]));
        }
        for y in 50..70 {
            for x in 100..144 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &[]);
        assert_eq!(regions.len(), 1, "零尺寸换行不应截断标签");
        // 区域高度取 max(tight 16, 字号 28 + 6) = 34（手写按字号渲染不被裁）
        assert_eq!((regions[0].y, regions[0].h), (52, 34));
        assert_eq!(img.get_pixel(120, 60), &image::Rgb([255, 255, 255]), "标签字应擦净");
        assert_eq!(img.get_pixel(100, 45), &image::Rgb([0, 0, 0]), "上表格线应保留");
        assert_eq!(img.get_pixel(100, 75), &image::Rgb([0, 0, 0]), "下表格线应保留");
    }

    #[test]
    fn extract_pdf_page_tags_rejects_tag_across_real_lines() {
        // 真跨行标签（第二行 y 明显不同）仍应被拒绝：否则整框擦除会跨过
        // 两行之间的表格线。
        let chars = vec![
            ExtractedChar {
                ch: '{', min_x: 100.0, min_y: 50.0, max_x: 106.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '{', min_x: 106.0, min_y: 50.0, max_x: 112.0, max_y: 70.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 52.0, tight_max_y: 68.0,
            },
            ExtractedChar {
                ch: '\r', min_x: 112.0, min_y: 85.0, max_x: 112.0, max_y: 85.0,
                font_size_pt: 0.0, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '\n', min_x: 112.0, min_y: 85.0, max_x: 112.0, max_y: 85.0,
                font_size_pt: 0.0, glyph_h_pt: 0.0, tight_min_y: 0.0, tight_max_y: 0.0,
            },
            ExtractedChar {
                ch: '姓', min_x: 112.0, min_y: 100.0, max_x: 122.0, max_y: 120.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 102.0, tight_max_y: 118.0,
            },
            ExtractedChar {
                ch: '名', min_x: 122.0, min_y: 100.0, max_x: 132.0, max_y: 120.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 102.0, tight_max_y: 118.0,
            },
            ExtractedChar {
                ch: '}', min_x: 132.0, min_y: 100.0, max_x: 138.0, max_y: 120.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 102.0, tight_max_y: 118.0,
            },
            ExtractedChar {
                ch: '}', min_x: 138.0, min_y: 100.0, max_x: 144.0, max_y: 120.0,
                font_size_pt: 10.5, glyph_h_pt: 10.0, tight_min_y: 102.0, tight_max_y: 118.0,
            },
        ];
        let mut img = image::RgbImage::from_pixel(400, 300, image::Rgb([255, 255, 255]));
        for y in 50..70 {
            for x in 100..144 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        for y in 100..120 {
            for x in 112..144 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let regions = extract_pdf_page_tags(&chars, 0, 200, 400, 300, &mut img, &[]);
        assert!(regions.is_empty(), "跨行标签不应被接受");
        assert_eq!(img.get_pixel(110, 60), &image::Rgb([0, 0, 0]), "跨行标签不应擦除");
        assert_eq!(img.get_pixel(120, 110), &image::Rgb([0, 0, 0]));
    }

    // 真实 PDF fixture 链路（不依赖 Word/LibreOffice，CI 三平台可跑）
    mod fixture_tests;
}
