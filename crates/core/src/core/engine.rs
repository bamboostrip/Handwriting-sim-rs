//! 渲染引擎：编排排版 + 笔画扰动，输出整页图像。
//!
//! 对应 Python 版 `HandwritingEngine`（默认 fast 后端）的接口：
//! `render_preview` / `generate` / `save_all`。
//! 支持双路径：纯文本路径（`text`）与段落路径（`paragraphs` 非空时启用，
//! 对齐/缩进/右对齐/跨页，见 layout::layout_paragraphs）。
//! 预览对超大背景（宽 > `PREVIEW_MAX_WIDTH`）做降采样并等比缩放空间参数，导出始终全分辨率。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::{RgbImage, RgbaImage};
use rand::{rngs::StdRng, SeedableRng};

use crate::core::font::FontFace;
use crate::core::grid;
use crate::core::ink;
use crate::core::layout;
use crate::core::math_render::MathFonts;
use crate::core::math_scan;
use crate::core::models::{
    Align, HandwritingParams, ParamsError, Paragraph, RenderDiagnostics, TextRegion,
};
use crate::core::perturb;
use crate::core::sdt::SdtStore;
use crate::core::shapes;

/// 引擎错误。
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("参数校验失败：{0}")]
    Params(#[from] ParamsError),
    #[error("页数超出上限：{pages} 页（最多 {max} 页，请检查文字区域/图形的页码）")]
    TooManyPages { pages: usize, max: usize },
    #[error("字体加载失败：{0}")]
    Font(String),
    #[error("背景图片加载失败：{0}")]
    Background(String),
    #[error("文档底图渲染失败：{0}")]
    Doc(String),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("图像处理失败：{0}")]
    Image(String),
    #[error("PDF 导出失败：{0}")]
    Pdf(String),
    #[error("页面区域过小，无法排版任何文字（请检查边距 / 字号 / 背景尺寸）")]
    TextAreaTooSmall,
    #[error("SDT 轨迹渲染失败：{0}")]
    Sdt(String),
}

/// 预览降采样的最大背景宽度阈值。
/// 对齐 Python 版 `_preview_max_width = 4096`：常见信纸/文档底图（A4@200dpi
/// 1654 宽、@300dpi 2480 宽）预览按全分辨率渲染，避免降采样把手写笔画
/// 变细碎裂、字间隙压缩后视觉上"挤在一起"（与导出观感不一致）；仅对
/// 超大背景（>4096，如高分辨扫描）兜底降采样控内存。
const PREVIEW_MAX_WIDTH: u32 = 4096;

/// 单次渲染的页数上限：防止坏页码（如 10000）把渲染循环撑到上万页并 OOM。
/// 2000 页已远超真实手写文档。
const MAX_RENDER_PAGES: usize = 2000;

/// 预览背景缓存（路径+修改时间 → (原始宽度, 缩略图)）。
///
/// 32MP 级背景解码+降采样需数秒；每次预览（换 seed 重画笔画）都重新处理
/// 是最大的重复开销，缓存后只有首次预览慢，后续亚秒级。最多保留 2 份，
/// 超限清空（预览场景通常只有一个背景）。
type PreviewBgEntry = Arc<(u32, RgbImage)>;
type PreviewBgMap = std::collections::HashMap<(String, u64), PreviewBgEntry>;
type PreviewBgCache = std::sync::OnceLock<std::sync::Mutex<PreviewBgMap>>;

static PREVIEW_BG_CACHE: PreviewBgCache = std::sync::OnceLock::new();

/// SDT 轨迹包缓存（路径 + 修改时间 → store）；打开同一个包跨预览复用字形缓存。
type SdtCache = std::sync::Mutex<
    std::collections::HashMap<(String, u64), Arc<SdtStore>>,
>;
static SDT_CACHE: std::sync::OnceLock<SdtCache> = std::sync::OnceLock::new();

/// 取当前参数使用的 SDT 轨迹包（未开启返回 None；缓存最多 2 份）。
fn sdt_store_for(params: &HandwritingParams) -> Result<Option<Arc<SdtStore>>, EngineError> {
    if !params.sdt_enabled {
        return Ok(None);
    }
    let custom = params.sdt_pack_path.trim();
    if !custom.is_empty() && !Path::new(custom).exists() {
        return Err(EngineError::Params(ParamsError::SdtPackMissingFile(
            custom.to_string(),
        )));
    }
    let (key, custom_path) = if custom.is_empty() {
        // 空路径 = 内置轨迹包（随二进制分发，不需要外部文件）。
        (("builtin://sdt_trajectories.zip".to_string(), 0u64), None)
    } else {
        let mtime = std::fs::metadata(custom)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        ((custom.to_string(), mtime), Some(Path::new(custom)))
    };
    let cache = SDT_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Some(store) = cache.lock().ok().and_then(|m| m.get(&key).cloned()) {
        return Ok(Some(store));
    }
    let store = Arc::new(match custom_path {
        Some(path) => SdtStore::open(path).map_err(EngineError::Sdt)?,
        None => SdtStore::open_bundled().map_err(EngineError::Sdt)?,
    });
    if let Ok(mut map) = cache.lock() {
        if map.len() >= 2 {
            map.clear();
        }
        map.insert(key, store.clone());
    }
    Ok(Some(store))
}

/// 加载字体并挂上 SDT 轨迹包（命中轨迹的字符由轨迹画，其余回退字体轮廓）。
fn load_font_attached(
    path: &str,
    size: f32,
    sdt: &Option<Arc<SdtStore>>,
) -> Result<FontFace, EngineError> {
    let mut face = FontFace::load(Path::new(path), size).map_err(EngineError::Font)?;
    if let Some(store) = sdt {
        face.set_sdt(Some(store.clone()));
    }
    Ok(face)
}

/// 区域是否按打印体渲染（区域自身、或绑定角色带打印标记）。
fn region_is_printed(params: &HandwritingParams, region: &TextRegion) -> bool {
    if region.printed {
        return true;
    }
    params
        .roles
        .iter()
        .find(|r| r.id == region.role_id && r.id != 0)
        .is_some_and(|r| r.printed || r.id == 1)
}

/// 不含 SDT 的字体表副本：打印体区域仍须走字体轮廓，连 run 级字体覆盖一起回退。
fn build_plain_font_map(
    font_map: &std::collections::HashMap<String, Arc<FontFace>>,
) -> Result<std::collections::HashMap<String, Arc<FontFace>>, EngineError> {
    let mut out = std::collections::HashMap::with_capacity(font_map.len());
    for (path, face) in font_map {
        out.insert(
            path.clone(),
            Arc::new(load_font_attached(path, face.size(), &None)?),
        );
    }
    Ok(out)
}

/// 背景缓存键：路径 + 文件修改时间（秒），文件被替换时自动失效。
fn bg_cache_key(path: &str) -> (String, u64) {
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (path.to_string(), mtime)
}

/// 按 `src_w`（原始背景宽度）等比缩放空间参数；无需降采样时原样返回。
fn scaled_params_for(params: &HandwritingParams, src_w: u32) -> HandwritingParams {
    if src_w <= PREVIEW_MAX_WIDTH {
        return params.clone();
    }
    let scale = PREVIEW_MAX_WIDTH as f32 / src_w as f32;
    let mut scaled = params.clone();
    for f in [
        &mut scaled.font_size, &mut scaled.line_spacing, &mut scaled.word_spacing,
        &mut scaled.left_margin, &mut scaled.right_margin,
        &mut scaled.top_margin, &mut scaled.bottom_margin,
        &mut scaled.word_spacing_sigma, &mut scaled.line_spacing_sigma,
        &mut scaled.font_size_sigma, &mut scaled.perturb_x_sigma,
        &mut scaled.perturb_y_sigma,
    ] {
        *f *= scale;
    }
    scaled.font_size = scaled.font_size.max(1.0);
    // 格子对齐坐标同样是空间参数：预览降采样后必须跟着缩，
    // 否则大背景预览里格子位置按导出像素落点、与缩略底图错位。
    if let Some(g) = scaled.grid.as_mut() {
        g.x0 *= scale;
        g.y0 *= scale;
        g.cell_w *= scale;
        g.row_step *= scale;
        g.cell_h *= scale;
    }
    // 角色逐项覆盖的空间参数（字号/字距/行距与 σ）必须随预览降采样等比缩放，
    // 否则超大背景预览中角色文字按导出尺寸渲染进降采样坐标空间
    // （预览字挤/溢出框选、与导出换行不一致）；旋转 σ 为弧度、
    // miswrite_rate 为比例，量纲无关不缩放
    for role in scaled.roles.iter_mut() {
        for f in [
            &mut role.font_size, &mut role.word_spacing, &mut role.line_spacing,
            &mut role.font_size_sigma, &mut role.word_spacing_sigma,
            &mut role.line_spacing_sigma, &mut role.perturb_x_sigma,
            &mut role.perturb_y_sigma,
        ] {
            if let Some(v) = f.as_mut() {
                *v *= scale;
            }
        }
        if let Some(fs) = role.font_size.as_mut() {
            *fs = fs.max(1.0);
        }
    }
    // 富文本 run 的字号覆盖同样是空间参数（含区域段落内的 runs）
    let scale_paragraph_runs = |paragraphs: &mut [Paragraph]| {
        for p in paragraphs.iter_mut() {
            for run in p.runs.iter_mut() {
                if let Some(fs) = run.style.font_size.as_mut() {
                    *fs = (*fs * scale).max(1.0);
                }
            }
        }
    };
    // 段落首行缩进同为空间参数，必须随预览降采样等比缩放，
    // 否则大背景预览中缩进相对字号偏大（如 2 字宽缩进显示为 4 字宽）
    for p in scaled.paragraphs.iter_mut() {
        p.first_line_indent *= scale;
    }
    scale_paragraph_runs(&mut scaled.paragraphs);
    // 框选区域同样按比例缩放到预览坐标（对齐 Python 版 `_scale_params_for_preview`：
    // 区域矩形 × scale、区域字号 × scale；深拷贝不污染原始参数）
        for r in scaled.regions.iter_mut() {
            r.x = (r.x as f64 * scale as f64).round() as i32;
            r.y = (r.y as f64 * scale as f64).round() as i32;
            r.w = ((r.w as f64 * scale as f64).round() as i32).max(1);
            r.h = ((r.h as f64 * scale as f64).round() as i32).max(1);
            if r.font_size > 0 {
                r.font_size = ((r.font_size as f64 * scale as f64).round() as i32).max(1);
            }
            for p in r.paragraphs.iter_mut() {
                p.first_line_indent *= scale;
            }
            scale_paragraph_runs(&mut r.paragraphs);
            // 检测行距同为空间参数（PDF 像素），必须随预览降采样等比缩放，
            // 否则预览中区域行距相对字号偏大、与导出行数不一致
            if let Some(m) = r.line_spacing.as_mut() {
                *m *= scale;
            }
            // 区域逐项覆盖的空间参数（字距/扰动 σ）同样缩放（对齐 Python 版
            // _downsample_preview；旋转 σ 为弧度量纲不缩放）
            if let Some(m) = r.word_spacing.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.word_spacing_sigma.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.line_spacing_sigma.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.font_size_sigma.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.perturb_x_sigma.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.perturb_y_sigma.as_mut() {
                *m *= scale;
            }
            if let Some(m) = r.margin_top.as_mut() { *m *= scale; }
            if let Some(m) = r.margin_bottom.as_mut() { *m *= scale; }
            if let Some(m) = r.margin_left.as_mut() { *m *= scale; }
            if let Some(m) = r.margin_right.as_mut() { *m *= scale; }
        }
    // 图形标注几何同样是空间量：预览降采样必须等比缩放 x/y/w/h/thickness/jitter
    // 与显式顶点，否则大背景预览中图形位置/粗细与导出不一致。
    // `page/fill/filled/seed` 与坐标量纲无关，保持原值。
    for s in scaled.shapes.iter_mut() {
        s.x *= scale;
        s.y *= scale;
        s.w *= scale;
        s.h *= scale;
        // 线宽缩后可能 <1px，按 1px 兜底，否则细线在预览中消失
        // （与字号同样的最小可见性处理，见上方 font_size.max(1.0)）
        s.thickness = (s.thickness * scale).max(1.0);
        s.jitter *= scale;
        for p in s.points.iter_mut() {
            p[0] *= scale;
            p[1] *= scale;
        }
    }
    scaled
}

/// 调试日志：`HANDWRITE_DEBUG=1` 时输出到 stderr（带耗时毫秒），否则静默。
/// 用于排查预览/导出卡死时的环节定位，不参与任何业务逻辑。
pub fn dbg_log(stage: &str, elapsed_ms: u128) {
    if std::env::var_os("HANDWRITE_DEBUG").is_some() {
        eprintln!("[引擎] {stage}：{elapsed_ms}ms");
    }
}

/// 渲染引擎接口。
pub trait Engine {
    /// 渲染第一页（预览用）。
    fn render_preview(&self, params: &HandwritingParams) -> Result<RgbaImage, EngineError>;
    /// 渲染全部页。
    fn render_pages(&self, params: &HandwritingParams) -> Result<Vec<RgbaImage>, EngineError>;
    /// 导出全部页到目录，返回文件路径列表。
    fn save_all(&self, params: &HandwritingParams, out_dir: &Path) -> Result<Vec<PathBuf>, EngineError>;
}

/// 默认引擎：纯 Rust 实现，seed 驱动，预览与导出同 seed 时逐像素一致。
pub struct DefaultEngine {
    seed: u64,
}

impl DefaultEngine {
    pub fn new(seed: u64) -> Self {
        Self { seed }
    }
}

impl DefaultEngine {
    fn load_background(path: &str) -> Result<RgbImage, EngineError> {
        image::open(path)
            .map_err(|e| EngineError::Background(format!("{path}: {e}")))
            .map(|img| img.to_rgb8())
    }

    /// 预览专用降采样加载：宽 > `PREVIEW_MAX_WIDTH` 时重采样 + 空间参数等比缩放。
    ///
    /// 重采样用 `fast_image_resize`（SIMD + rayon 多线程）：实测 32MP 背景 Lanczos3
    /// 降采样 79s → ~2s；`image::imageops::resize` 对千万像素级输入极慢（单线程朴素实现）。
    /// 结果按路径+修改时间缓存：首次预览后，后续预览（换 seed）直接复用缩略图。
    fn load_background_for_preview(
        params: &HandwritingParams,
    ) -> Result<(RgbImage, HandwritingParams), EngineError> {
        let t0 = std::time::Instant::now();
        let key = bg_cache_key(&params.background_path);

        // 缓存命中：直接复用缩略图，仅重算缩放参数（毫秒级）
        if let Some(entry) = PREVIEW_BG_CACHE
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap()
            .get(&key)
        {
            let (src_w, thumb) = (entry.0, &entry.1);
            let scaled = scaled_params_for(params, src_w);
            dbg_log(
                &format!("背景命中缓存（原始宽 {src_w}px，缩略图 {}x{}）", thumb.width(), thumb.height()),
                t0.elapsed().as_millis(),
            );
            return Ok((thumb.clone(), scaled));
        }

        let bg = Self::load_background(&params.background_path)?;
        let src_w = bg.width();
        let scaled = scaled_params_for(params, src_w);
        let thumb = if bg.width() <= PREVIEW_MAX_WIDTH {
            bg
        } else {
            let scale = PREVIEW_MAX_WIDTH as f32 / bg.width() as f32;
            let new_height = (bg.height() as f32 * scale).round().max(1.0) as u32;
            let (src_w, src_h) = (bg.width(), bg.height());
            let src = fast_image_resize::images::Image::from_vec_u8(
                src_w,
                src_h,
                bg.into_raw(),
                fast_image_resize::PixelType::U8x3,
            )
            .map_err(|e| EngineError::Image(format!("构造重采样源图失败：{e}")))?;
            let mut dst = fast_image_resize::images::Image::new(
                PREVIEW_MAX_WIDTH,
                new_height,
                fast_image_resize::PixelType::U8x3,
            );
            let mut resizer = fast_image_resize::Resizer::new();
            resizer
                .resize(&src, &mut dst, &fast_image_resize::ResizeOptions::new())
                .map_err(|e| EngineError::Image(format!("背景降采样失败：{e}")))?;
            RgbImage::from_raw(PREVIEW_MAX_WIDTH, new_height, dst.into_vec())
                .ok_or_else(|| EngineError::Image("背景降采样输出尺寸异常".into()))?
        };
        dbg_log(
            &format!("背景加载+降采样（{}x{} → {}x{}）", src_w, thumb.height() * src_w / thumb.width().max(1), thumb.width(), thumb.height()),
            t0.elapsed().as_millis(),
        );
        {
            let mut map = PREVIEW_BG_CACHE
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap();
            if map.len() >= 2 {
                map.clear();
            }
            map.insert(key, Arc::new((src_w, thumb.clone())));
        }
        Ok((thumb, scaled))
    }

    // ------------------------------------------------------------------
    // 多页背景与区域合成
    // ------------------------------------------------------------------

    /// 第 index 页（0 基）背景文件路径：多页文档超出自身页数时复用最后一页；
    /// 无多页背景时恒为 `background_path`。对齐 Python 版 `_page_background` 取路逻辑。
    fn background_page_path(params: &HandwritingParams, index: usize) -> String {
        if params.background_pages.is_empty() {
            params.background_path.clone()
        } else {
            params.background_pages[index.min(params.background_pages.len() - 1)].clone()
        }
    }

    /// 把背景图缩放到统一页面尺寸（某页与首页尺寸不同时对齐首页，保证排版坐标一致）。
    fn resize_to_size(img: RgbImage, width: u32, height: u32) -> RgbImage {
        if img.width() == width && img.height() == height {
            return img;
        }
        image::imageops::resize(&img, width, height, image::imageops::FilterType::Lanczos3)
    }

    /// 构造区域局部的渲染参数：独立字体/字号；逐区域排版/扰动/错字覆盖项；
    /// 支持继承关联的 HandwritingRole 属性；
    /// 打印体关闭全部扰动（覆盖项之后应用，打印语义始终占优）。
    /// 区域以矩形自身为界，不再叠加整页边距（对齐 Python 版 `_region_params`）。
    fn region_local_params(params: &HandwritingParams, region: &TextRegion) -> HandwritingParams {
        let mut rp = params.clone();
        rp.text = region.text.clone();
        rp.paragraphs = Vec::new();
        rp.regions = Vec::new();
        rp.left_margin = region.margin_left.unwrap_or(0.0);
        rp.right_margin = region.margin_right.unwrap_or(0.0);
        rp.top_margin = region.margin_top.unwrap_or(0.0);
        rp.bottom_margin = region.margin_bottom.unwrap_or(0.0);

        let mut is_printed = region.printed;

        // 1. 继承 HandwritingRole (匹配 region.role_id)
        let role = params.roles.iter().find(|r| r.id == region.role_id && r.id != 0);
        if let Some(role) = role {
            if !role.font_path.is_empty() && region.font_path.is_empty() {
                rp.font_path = role.font_path.clone();
            }
            if let Some(fill) = role.fill {
                if region.fill.is_none() {
                    rp.fill = fill;
                }
            }
            if role.printed || role.id == 1 {
                is_printed = true;
            }
            if let Some(fs) = role.font_size {
                if region.font_size == 0 {
                    rp.font_size = fs;
                }
            }
            if let Some(ws) = role.word_spacing {
                if region.word_spacing.is_none() {
                    rp.word_spacing = ws;
                }
            }
            if let Some(s) = role.font_size_sigma {
                if region.font_size_sigma.is_none() {
                    rp.font_size_sigma = s;
                }
            }
            if let Some(s) = role.word_spacing_sigma {
                if region.word_spacing_sigma.is_none() {
                    rp.word_spacing_sigma = s;
                }
            }
            if let Some(s) = role.line_spacing_sigma {
                if region.line_spacing_sigma.is_none() {
                    rp.line_spacing_sigma = s;
                }
            }
            if let Some(s) = role.perturb_x_sigma {
                if region.perturb_x_sigma.is_none() {
                    rp.perturb_x_sigma = s;
                }
            }
            if let Some(s) = role.perturb_y_sigma {
                if region.perturb_y_sigma.is_none() {
                    rp.perturb_y_sigma = s;
                }
            }
            if let Some(s) = role.perturb_theta_sigma {
                if region.perturb_theta_sigma.is_none() {
                    rp.perturb_theta_sigma = s;
                }
            }
            if let Some(r) = role.miswrite_rate {
                if region.miswrite_rate.is_none() {
                    rp.miswrite_rate = r;
                }
            }
            if let Some(st) = role.miswrite_strikeout_style {
                if region.miswrite_strikeout_style.is_none() {
                    rp.miswrite_strikeout_style = st;
                }
            }
        }

        // 2. 应用区域级显式覆盖项
        if !region.font_path.is_empty() {
            rp.font_path = region.font_path.clone();
        }
        if region.font_size > 0 {
            rp.font_size = region.font_size as f32;
        }

        // 行间距处理：
        // - 若 region.line_spacing 为 Some(v)，则 rp.line_spacing = v；
        // - 若 region.line_spacing 为 None：
        //   - 若关联 role 指定了 line_spacing，则继承 role.line_spacing；
        //   - 若为多行区域 (h > font_size * 2.0)，自动设置自然行间距 (font_size * 0.35).round()；
        //   - 若为单行区域 (h <= font_size * 2.0)，行间距为 0.0。
        if let Some(v) = region.line_spacing {
            rp.line_spacing = v;
        } else if let Some(role_ls) = role.and_then(|r| r.line_spacing) {
            rp.line_spacing = role_ls;
        } else if region.h as f32 > rp.font_size * 2.0 {
            rp.line_spacing = (rp.font_size * 0.35).round();
        } else {
            rp.line_spacing = 0.0;
        }
        if let Some(v) = region.word_spacing_sigma {
            rp.word_spacing_sigma = v;
        }
        if let Some(v) = region.line_spacing_sigma {
            rp.line_spacing_sigma = v;
        }
        if let Some(v) = region.font_size_sigma {
            rp.font_size_sigma = v;
        }
        if let Some(v) = region.perturb_x_sigma {
            rp.perturb_x_sigma = v;
        }
        if let Some(v) = region.perturb_y_sigma {
            rp.perturb_y_sigma = v;
        }
        if let Some(v) = region.perturb_theta_sigma {
            rp.perturb_theta_sigma = v;
        }
        if let Some(v) = region.miswrite_rate {
            rp.miswrite_rate = v;
        }
        if let Some(s) = region.miswrite_strikeout_style {
            rp.miswrite_strikeout_style = s;
        }
        if let Some(c) = region.fill {
            rp.fill = c;
        }
        if region.printed {
            is_printed = true;
        }

        // 段落/对齐/首行缩进：
        if !region.paragraphs.is_empty() {
            rp.paragraphs = region.paragraphs.clone();
            rp.text.clear();
        } else if region.align != 0 || region.indent_em > 0.0 {
            rp.paragraphs = vec![Paragraph {
                text: region.text.clone(),
                align: match region.align {
                    1 => Align::Center,
                    2 => Align::Right,
                    _ => Align::Left,
                },
                first_line_indent: region.indent_em * rp.font_size,
                font_family: None,
                runs: Vec::new(),
            }];
        } else if region.text.contains('\n') {
            rp.paragraphs = region
                .text
                .split('\n')
                .map(|t| Paragraph {
                    text: t.to_string(),
                    align: Align::Left,
                    first_line_indent: 0.0,
                    font_family: None,
                    runs: Vec::new(),
                })
                .collect();
        } else {
            rp.text = region.text.clone();
        }

        // 打印体：零扰动、零错字（优先于任何覆盖项）
        if is_printed {
            rp.word_spacing_sigma = 0.0;
            rp.line_spacing_sigma = 0.0;
            rp.font_size_sigma = 0.0;
            rp.perturb_x_sigma = 0.0;
            rp.perturb_y_sigma = 0.0;
            rp.perturb_theta_sigma = 0.0;
            rp.miswrite_rate = 0.0;
        }

        // 噪声类参数按区域字号相对主字号的比例缩放：sigma 是绝对像素值，在主
        // 文字字号下调出来的数值直接套到小字号区域会相对放大数倍（视觉上字被
        // "摇散"）。均值类（字间距/行距）与旋转（弧度量）保持原值不缩放。
        let k = rp.font_size / params.font_size.max(1.0);
        if (k - 1.0).abs() > 1e-3 {
            rp.word_spacing_sigma *= k;
            rp.line_spacing_sigma *= k;
            rp.font_size_sigma *= k;
            rp.perturb_x_sigma *= k;
            rp.perturb_y_sigma *= k;
        }

        // 行距按盒高收敛：多行区域（带换行的提取文本）若按检测行距放不下，
        // 会把末尾行挤出盒外被裁掉。估计行数需计入行内换行余量（逐行 ceil），
        // 以"每行均分盒高"为上限收紧行距，保证内容完整优先于行距还原。
        let split_lines: Vec<&str> = region.text.split('\n').collect();
        if split_lines.len() >= 2 {
            let char_budget =
                ((region.w as f32 - rp.left_margin - rp.right_margin) / rp.font_size * 0.95)
                    .floor()
                    .max(1.0);
            let est_lines: usize = split_lines
                .iter()
                .map(|l| ((l.chars().count() as f32 / char_budget).ceil() as usize).max(1))
                .sum();
            let ls_fit = region.h as f32 / est_lines as f32 - rp.font_size;
            if ls_fit > 0.0 && rp.line_spacing > ls_fit {
                rp.line_spacing = ls_fit;
            }
        }
        rp
    }

    /// 每区域独立排版随机源：由主 seed 派生的确定性字符串种子
    /// （对齐 Python 版 `random.Random(f"{seed}|region{index}")` 的派生方式，
    /// 经哈希映射到 u64；相同 seed 下预览与导出完全一致）。
    /// 区域排版：返回 `rw × (rh*4)` 的墨迹掩码（调用方按需裁剪到盒高）。
    ///
    /// 画布给足 4 倍盒高，避免"最后一行放不下被分到下一页"而被整行丢弃；
    /// 同一份实现同时服务渲染（裁到 `rh`）与区域自动撑高（扫描墨迹末行）。
    #[allow(clippy::too_many_arguments)]
    fn region_mask(
        region: &TextRegion,
        rp: &HandwritingParams,
        font_r: &FontFace,
        font_map: &std::collections::HashMap<String, Arc<FontFace>>,
        rng: &mut StdRng,
        rw: usize,
        rh: usize,
        math: Option<&mut layout::MathCtx<'_>>,
    ) -> Vec<bool> {
        let canvas_h = rh.saturating_mul(4).max(1);
        let resolver = |p: &str| font_map.get(p).map(|f| f.as_ref());
        if !rp.paragraphs.is_empty() {
            layout::layout_paragraphs_styled_with_math(
                rp,
                font_r,
                Some(&resolver),
                rng,
                &rp.paragraphs,
                rw,
                canvas_h,
                math,
            )
            .into_iter()
            .next()
            .map(|p| p.to_combined_mask(rw, canvas_h))
            .unwrap_or_else(|| vec![false; rw * canvas_h])
        } else if math.is_some() && math_scan::contains_math(&region.text) {
            // 含公式的纯文本转段落路径（与正文同一条规则）
            let paragraphs: Vec<Paragraph> = region
                .text
                .split('\n')
                .map(|line| Paragraph {
                    text: line.to_string(),
                    first_line_indent: 0.0,
                    ..Default::default()
                })
                .collect();
            layout::layout_paragraphs_styled_with_math(
                rp,
                font_r,
                Some(&resolver),
                rng,
                &paragraphs,
                rw,
                canvas_h,
                math,
            )
            .into_iter()
            .next()
            .map(|p| p.to_combined_mask(rw, canvas_h))
            .unwrap_or_else(|| vec![false; rw * canvas_h])
        } else {
            layout::layout_text(rp, font_r, rng, &region.text, 0, rw, canvas_h, true).mask
        }
    }

    /// 每个**含公式**区域"内容实际需要的高度"（像素，区域自身坐标系）。
    ///
    /// 编辑器在公式确认后调用：返回值大于当前区域高就把区域撑高（上限由前端按页面高截断）。
    /// 不含公式的区域不返回（普通排版不需要自动撑高）。
    pub fn measure_region_heights(
        &self,
        params: &HandwritingParams,
    ) -> Result<Vec<(usize, f32)>, EngineError> {
        let mut out = Vec::new();
        if !params.math_enabled {
            return Ok(out);
        }
        let sdt = sdt_store_for(params)?;
        let font_map = DefaultEngine::preload_fonts(params)?;
        let default_font = match font_map.get(&params.font_path) {
            Some(f) => f.clone(),
            None => Arc::new(
                load_font_attached(&params.font_path, params.font_size, &sdt)?,
            ),
        };
        let fonts = MathFonts::global();
        let mut plain_fonts: Option<std::collections::HashMap<String, Arc<FontFace>>> = None;
        for (index, region) in params.regions.iter().enumerate() {
            let has_math = math_scan::contains_math(&region.text)
                || region.paragraphs.iter().any(|p| {
                    math_scan::contains_math(&p.text)
                        || p.runs.iter().any(|r| math_scan::contains_math(&r.text))
                });
            if !has_math {
                continue;
            }
            let rp = DefaultEngine::region_local_params(params, region);
            let printed = region_is_printed(params, region);
            let font_source: &std::collections::HashMap<String, Arc<FontFace>> =
                if printed && sdt.is_some() {
                    if plain_fonts.is_none() {
                        plain_fonts = Some(build_plain_font_map(&font_map)?);
                    }
                    plain_fonts.as_ref().unwrap()
                } else {
                    &font_map
                };
            let font_r = if let Some(f) = font_source.get(&rp.font_path) {
                f.clone()
            } else if printed {
                Arc::new(load_font_attached(&rp.font_path, rp.font_size, &None)?)
            } else {
                default_font.clone()
            };
            let (rw, rh) = (region.w.max(1) as usize, region.h.max(1) as usize);
            let mut rng = StdRng::seed_from_u64(DefaultEngine::region_seed(self.seed, index));
            let mut ctx = layout::MathCtx {
                fonts,
                diag: Vec::new(),
                seed: self.seed ^ 0x51ED_270B_9C4A_1F3D,
                region: Some(index),
                para: 0,
            };
            let mask = Self::region_mask(
                region,
                &rp,
                &font_r,
                font_source,
                &mut rng,
                rw,
                rh,
                Some(&mut ctx),
            );
            let canvas_h = rh.saturating_mul(4).max(1);
            let last_ink = (0..canvas_h)
                .rev()
                .find(|&y| mask[y * rw..(y + 1) * rw].iter().any(|&b| b));
            let needed = last_ink.map(|y| y as f32 + 1.0).unwrap_or(rh as f32);
            out.push((index, needed.max(rh as f32)));
        }
        Ok(out)
    }

    fn region_seed(seed: u64, index: usize) -> u64 {
        use std::hash::{Hash, Hasher};
        let text = format!("{seed}|region{index}");
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    }

    /// 笔画扰动的独立随机源（区域路径专用，避免与排版流交叉影响）。
    fn perturb_seed(seed: u64) -> u64 {
        use std::hash::{Hash, Hasher};
        let text = format!("{seed}|perturb");
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    }

    /// 预加载参数中涉及的所有字体文件。
    fn preload_fonts(
        params: &HandwritingParams,
    ) -> Result<std::collections::HashMap<String, Arc<FontFace>>, EngineError> {
        let sdt = sdt_store_for(params)?;
        let mut map = std::collections::HashMap::new();
        let mut to_load: Vec<(String, f32)> = Vec::new();
        if !params.font_path.is_empty() {
            to_load.push((params.font_path.clone(), params.font_size));
        }
        for role in &params.roles {
            if !role.font_path.is_empty() {
                to_load.push((
                    role.font_path.clone(),
                    role.font_size.unwrap_or(params.font_size),
                ));
            }
        }
        for para in &params.paragraphs {
            for run in para.effective_runs() {
                if let Some(font_path) = &run.style.font_path {
                    if !font_path.is_empty() {
                        to_load.push((
                            font_path.clone(),
                            run.style.font_size.unwrap_or(params.font_size),
                        ));
                    }
                }
            }
        }
        for region in &params.regions {
            let role = params.roles.iter().find(|r| r.id == region.role_id && r.id != 0);
            let font_path = if !region.font_path.is_empty() {
                Some(region.font_path.clone())
            } else if let Some(role) = role {
                if !role.font_path.is_empty() {
                    Some(role.font_path.clone())
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(path) = font_path {
                let size = if region.font_size > 0 {
                    region.font_size as f32
                } else if let Some(fs) = role.and_then(|r| r.font_size) {
                    fs
                } else {
                    params.font_size
                };
                to_load.push((path, size));
            }
            for para in &region.paragraphs {
                for run in para.effective_runs() {
                    if let Some(font_path) = &run.style.font_path {
                        if !font_path.is_empty() {
                            to_load.push((
                                font_path.clone(),
                                run.style.font_size.unwrap_or(params.font_size),
                            ));
                        }
                    }
                }
            }
        }
        for (path, size) in to_load {
            if let std::collections::hash_map::Entry::Vacant(e) = map.entry(path) {
                let font = load_font_attached(e.key(), size, &sdt)?;
                e.insert(Arc::new(font));
            }
        }
        Ok(map)
    }

    /// 主文字（text 或 paragraphs）的逐页墨迹分层掩码；无文字返回空。
    /// 返回值第二项为「排版停滞」标志：纯文本路径某页一个字都没消费
    /// （文本区过小）时为 true，调用方据此报 `TextAreaTooSmall` 而不是
    /// 无限追加空白页（保持既有回归语义）。
    fn main_page_masks(
        params: &HandwritingParams,
        font: &FontFace,
        font_map: Option<&std::collections::HashMap<String, Arc<FontFace>>>,
        rng: &mut StdRng,
        width: usize,
        height: usize,
        math: Option<&mut layout::MathCtx<'_>>,
    ) -> (Vec<layout::StyledPage>, bool) {
        let resolver = |p: &str| font_map.and_then(|m| m.get(p)).map(|f| f.as_ref());
        if !params.paragraphs.is_empty() {
            // 段落正文同样支持格子对齐（导入 docx / Markdown 的正文走这里）。
            // 格子模式下不识别公式（与纯文本格子一致），$ 按普通字符占格。
            if let Some(grid_layout) = params.grid.as_ref() {
                let pages = grid::layout_grid_paragraphs_styled(
                    params,
                    font,
                    Some(&resolver),
                    rng,
                    &params.paragraphs,
                    width,
                    height,
                    grid_layout,
                );
                return (pages, false);
            }
            let pages = layout::layout_paragraphs_styled_with_math(
                params,
                font,
                Some(&resolver),
                rng,
                &params.paragraphs,
                width,
                height,
                math,
            );
            return (pages, false);
        }

        if params.text.trim().is_empty() {
            return (Vec::new(), false);
        }

        // 含公式的纯文本 → 转段落路径（§5.6 第 8、10 点）：
        // 公式是行内盒子，纯文本路径的 LayoutResult 承载不了行高补偿。
        // 格子模式下不转：一字一格是硬约束，公式会破坏格距，`$` 按普通字符排。
        if params.grid.is_none() && math.is_some() && math_scan::contains_math(&params.text) {
            let paragraphs: Vec<Paragraph> = params
                .text
                .split('\n')
                .map(|line| Paragraph {
                    text: line.to_string(),
                    ..Default::default()
                })
                .collect();
            let pages = layout::layout_paragraphs_styled_with_math(
                params,
                font,
                Some(&resolver),
                rng,
                &paragraphs,
                width,
                height,
                math,
            );
            // `stalled` 语义迁移：文本非空但一页都没排出墨迹 = 文本区过小
            let has_ink = pages
                .iter()
                .any(|p| p.layers.iter().any(|l| l.mask.iter().any(|&b| b)));
            return (pages, !has_ink);
        }

        let mut pages = Vec::new();
        let total_chars = params.text.chars().count();
        let mut start = 0usize;
        let mut stalled = false;
        let default_style = layout::PerturbStyle::new(
            params.fill,
            false,
            params.perturb_x_sigma,
            params.perturb_y_sigma,
            params.perturb_theta_sigma,
        );
        loop {
            let result = match params.grid.as_ref() {
                Some(grid_layout) => grid::layout_grid_text(
                    params,
                    font,
                    rng,
                    &params.text,
                    start,
                    width,
                    height,
                    grid_layout,
                ),
                None => layout::layout_text(
                    params,
                    font,
                    rng,
                    &params.text,
                    start,
                    width,
                    height,
                    false,
                ),
            };
            let no_progress = result.consumed <= start;
            start = result.consumed;
            pages.push(layout::StyledPage {
                layers: vec![layout::StyledLayer {
                    style: default_style.clone(),
                    mask: result.mask,
                }],
            });
            if start >= total_chars {
                break;
            }
            if no_progress {
                stalled = true;
                break;
            }
        }
        (pages, stalled)
    }
}

/// 一个框选区域的预计算条目：局部参数、页面偏移/尺寸、单页掩码、目标页。
struct RegionEntry {
    local_params: HandwritingParams,
    /// 打印体区域（打印语义优先，墨迹级后处理不参与）。
    printed: bool,
    ox: usize,
    oy: usize,
    rw: usize,
    rh: usize,
    mask: Vec<bool>,
    /// 目标渲染页索引（0 基）。
    target_page: usize,
}

/// 统一的多页生成器：预览（降采样参数 + 缩略底图）与导出（原始参数 +
/// 全分辨率底图）共用同一段编排逻辑，保证同 seed 输出一致。
///
/// `first_background` 为第 1 页背景（决定画布尺寸），`page_background(index)`
/// 返回第 index 页已缩放到统一尺寸的背景。
fn generate_pages_with(
    params: &HandwritingParams,
    font: Option<&FontFace>,
    seed: u64,
    first_background: Arc<RgbImage>,
    page_background: &dyn Fn(usize) -> Result<Arc<RgbImage>, EngineError>,
    diag: &mut RenderDiagnostics,
) -> Result<Vec<RgbaImage>, EngineError> {
    let width = first_background.width() as usize;
    let height = first_background.height() as usize;

    // 公式上下文：`math_enabled = false` 时给 None，整条流水线退回原路径。
    let math_fonts = MathFonts::global();
    let math_seed = seed ^ 0x9E37_79B9_7F4A_7C15;
    let t_stage = std::time::Instant::now();

    // 纯图形/纯背景文档不需要字体：此时不要预加载（否则一个失效的 font_path
    // 会让「只画符号」的文档报 Font 错误，与「图形不依赖字体」的设计矛盾）。
    let font_map = if has_renderable_content(params) {
        DefaultEngine::preload_fonts(params)?
    } else {
        std::collections::HashMap::new()
    };

    // ---- 主文字逐页掩码（无文字时为空 → 纯背景路径） ----
    let main_rng = &mut StdRng::seed_from_u64(seed);
    let mut main_math = params.math_enabled.then(|| layout::MathCtx {
        fonts: math_fonts,
        diag: Vec::new(),
        seed: math_seed,
        region: None,
        para: 0,
    });
    let (main_pages, stalled) = match font {
        Some(f) => DefaultEngine::main_page_masks(
            params,
            f,
            Some(&font_map),
            main_rng,
            width,
            height,
            main_math.as_mut(),
        ),
        None => (Vec::new(), false),
    };
    if let Some(ctx) = main_math {
        diag.math.extend(ctx.diag);
    }
    dbg_log("主文字逐页掩码完成", t_stage.elapsed().as_millis());
    if stalled {
        return Err(EngineError::TextAreaTooSmall);
    }

    // ---- 区域条目：每区域独立字体/参数/随机源（对齐 `_pages_with_regions`） ----
    let mut entries: Vec<RegionEntry> = Vec::new();
    let sdt = sdt_store_for(params)?;
    let mut plain_fonts: Option<std::collections::HashMap<String, Arc<FontFace>>> = None;
    for (index, region) in params.regions.iter().enumerate() {
        if region.text.trim().is_empty() {
            continue;
        }
        let ox = (region.x.max(0) as usize).min(width.saturating_sub(1));
        let oy = (region.y.max(0) as usize).min(height.saturating_sub(1));
        let rw = (region.w.max(1) as usize).min(width.saturating_sub(ox)).max(1);
        let rh = (region.h.max(1) as usize).min(height.saturating_sub(oy)).max(1);
        let rp = DefaultEngine::region_local_params(params, region);
        let printed = region_is_printed(params, region);
        // 打印体区域：连 run 级字体覆盖都不能挂 SDT（打印语义始终占优）。
        let font_source: &std::collections::HashMap<String, Arc<FontFace>> =
            if printed && sdt.is_some() {
                if plain_fonts.is_none() {
                    plain_fonts = Some(build_plain_font_map(&font_map)?);
                }
                plain_fonts.as_ref().unwrap()
            } else {
                &font_map
            };
        let font_r = if let Some(cached) = font_source.get(&rp.font_path) {
            cached.clone()
        } else if printed {
            Arc::new(load_font_attached(&rp.font_path, rp.font_size, &None)?)
        } else {
            Arc::new(load_font_attached(&rp.font_path, rp.font_size, &sdt)?)
        };
        let rrand = &mut StdRng::seed_from_u64(DefaultEngine::region_seed(seed, index));
        let mut region_math = params.math_enabled.then(|| layout::MathCtx {
            fonts: math_fonts,
            diag: Vec::new(),
            seed: math_seed ^ (index as u64 + 1).wrapping_mul(0x2545_F491_4F6C_DD1D),
            region: Some(index),
            para: 0,
        });
        // 区域排版（画布给足 4 倍盒高，越界墨迹最终裁回盒内）。
        let mut mask = DefaultEngine::region_mask(
            region,
            &rp,
            &font_r,
            font_source,
            rrand,
            rw,
            rh,
            region_math.as_mut(),
        );
        mask.truncate(rw * rh);
        if let Some(ctx) = region_math {
            diag.math.extend(ctx.diag);
        }
        entries.push(RegionEntry {
            local_params: rp,
            printed,
            ox,
            oy,
            rw,
            rh,
            mask,
            target_page: region.page.max(1) as usize - 1,
        });
    }

    // ---- 总页数 = 主文字 / 背景页数 / 各区域或图形所在页的最大值（至少 1 页） ----
    let n_pages = main_pages
        .len()
        .max(params.background_pages.len())
        .max(entries.iter().map(|e| e.target_page + 1).max().unwrap_or(0))
        // 图形所在页必须计入，否则「只有图形、没有文字」的末页会被丢掉
        .max(
            params
                .shapes
                .iter()
                .map(|s| s.page.max(1) as usize)
                .max()
                .unwrap_or(0),
        )
        .max(1);

    // 页数兜底：`n_pages` 由「文字区域/图形页码 / 背景页数」直接决定，
    // 一个坏页码（如 10000）会把渲染循环撑到上万页并 OOM（A4@300dpi 每页约 33MiB）。
    // 2000 页已远超真实手写文档，超过直接报错而不是硬撑。
    if n_pages > MAX_RENDER_PAGES {
        return Err(EngineError::TooManyPages {
            pages: n_pages,
            max: MAX_RENDER_PAGES,
        });
    }

    let perturb_rng = &mut StdRng::seed_from_u64(DefaultEngine::perturb_seed(seed));
    let ink_active = params.ink.is_active();
    let mut out: Vec<RgbaImage> = Vec::with_capacity(n_pages);
    let mut ms_bg = 0u128;
    let mut ms_region = 0u128;
    let mut ms_main = 0u128;
    let mut ms_shape = 0u128;
    let mut ms_rgba = 0u128;
    for page_index in 0..n_pages {
        let tp = std::time::Instant::now();
        let bg = page_background(page_index)?;
        let mut canvas = bg.as_raw().clone();
        ms_bg += tp.elapsed().as_millis();
        let tp = std::time::Instant::now();
        // 区域先合成（仅在指定 target_page 渲染，重叠时主文字在上）
        for (entry_index, e) in entries.iter().enumerate() {
            if page_index != e.target_page {
                continue;
            }
            if ink_active && !e.printed {
                // 墨迹后处理走 alpha 层：四周留出扰动可能越界的余量。
                // 平移与旋转（绕笔画包围盒中心）都会把墨迹推出区域框：
                // 位移按 3σ 取上界，旋转项用区域对角线一半作为最大半径；上限 512px
                // 防止极端参数把 alpha 缓冲撑爆。
                let diag = ((e.rw * e.rw + e.rh * e.rh) as f32).sqrt();
                let shift = e
                    .local_params
                    .perturb_x_sigma
                    .max(e.local_params.perturb_y_sigma)
                    .max(0.0)
                    + 0.5 * diag * e.local_params.perturb_theta_sigma.max(0.0);
                let pad = ((shift * 3.0).ceil() as usize).clamp(2, 512) + 2;
                let (mut alpha, aw, ah) = perturb::perturbed_region_alpha(
                    &e.mask,
                    e.rw,
                    e.rh,
                    &e.local_params,
                    perturb_rng,
                    pad,
                );
                ink::apply_and_blend(
                    &mut alpha,
                    aw,
                    ah,
                    &params.ink,
                    e.local_params.font_size,
                    e.local_params.fill,
                    &mut canvas,
                    width,
                    height,
                    e.ox as isize - pad as isize,
                    e.oy as isize - pad as isize,
                    ink::effect_seed(seed, "region", page_index, entry_index),
                );
            } else {
                perturb::perturb_region_into(
                    &e.mask,
                    e.rw,
                    e.rh,
                    &e.local_params,
                    perturb_rng,
                    e.ox,
                    e.oy,
                    &mut canvas,
                    width,
                    height,
                );
            }
        }
        ms_region += tp.elapsed().as_millis();
        let tp = std::time::Instant::now();
        // 主文字后合成：以当前画布为底（含区域墨迹），分层扰动/打印写入
        if page_index < main_pages.len() {
            for (layer_index, layer) in main_pages[page_index].layers.iter().enumerate() {
                if !layer.mask.iter().any(|&b| b) {
                    continue;
                }
                if ink_active && !layer.style.printed {
                    // 先按笔画扰动出墨迹 alpha 层，再做弹性 / 浓淡 / 飞白后处理。
                    let mut alpha = perturb::perturbed_layer_alpha(
                        &layer.mask,
                        width,
                        height,
                        &layer.style,
                        perturb_rng,
                    );
                    ink::apply_and_blend(
                        &mut alpha,
                        width,
                        height,
                        &params.ink,
                        params.font_size,
                        layer.style.fill,
                        &mut canvas,
                        width,
                        height,
                        0,
                        0,
                        ink::effect_seed(seed, "main", page_index, layer_index),
                    );
                } else {
                    perturb::perturb_styled_layer_into(
                        &layer.mask,
                        width,
                        height,
                        &layer.style,
                        perturb_rng,
                        &mut canvas,
                    );
                }
            }
        }
        ms_main += tp.elapsed().as_millis();
        let tp = std::time::Instant::now();
        // 图形标注最后合成（批注语义：默认压在文字之上）。
        //
        // **逐个图形合成，而不是按颜色合并**：
        // - 数组顺序 = 叠放顺序（后画的在上层），前端列表的「上移/下移一层」才有意义；
        // - 命中测试也按数组倒序，视觉层次与点选结果一致（按色合并时两者会错位）；
        // - 图形自身已在几何阶段注入手绘抖动，合成层做「零扰动直写」
        //   （`perturb::draw_printed_mask`，等价于 σ=0 分支）：
        //   不对整条线做旋转/平移，也不消耗 `perturb_rng`，
        //   因此既有文字层的随机数消耗顺序不变（同 seed 预览=导出仍然成立）。
        //
        // 每个图形只在**自身包围盒**内分配掩码并直写（而非整页 mask + 整页扫描）：
        // A4@300dpi 整页掩码 8.3MiB，50 个图形就是 400+MiB 的内存流量／页；
        // 局部化后开销只与图形面积相关，且不随页面上图形数线性增长。
        for shape in params
            .shapes
            .iter()
            .filter(|s| s.page.max(1) as usize - 1 == page_index)
        {
            let color = shape.fill.unwrap_or(params.fill);
            let Some((bx, by, bw, bh, cov)) = shapes::shape_coverage(shape, width, height) else {
                continue; // 完全在页面外 / 退化尺寸
            };
            if !cov.iter().any(|&a| a > 0.004) {
                continue;
            }
            // 覆盖率 → 画布：按 alpha 混合写入，而不是布尔掩码直写。
            // 图形自身已带 1px 抗锯齿与像素级毛边，直写会把软边重新拍成硬边，
            // 于是「手绘」又变回「矢量图形」——这一步是柔边落墨的关键。
            let (cr, cg, cb) = (
                f32::from(color[0]),
                f32::from(color[1]),
                f32::from(color[2]),
            );
            let page_row = width * 3;
            for row in 0..bh {
                let ty = by + row;
                if ty >= height {
                    break;
                }
                let src = &cov[row * bw..(row + 1) * bw];
                let dst_row = &mut canvas[ty * page_row + bx * 3..];
                for (col, &a) in src.iter().enumerate() {
                    if a <= 0.004 {
                        continue;
                    }
                    let t = col * 3;
                    if t + 2 >= dst_row.len() {
                        continue;
                    }
                    let a = a.min(1.0);
                    let inv = 1.0 - a;
                    let px = &mut dst_row[t..t + 3];
                    px[0] = (cr * a + f32::from(px[0]) * inv).round().clamp(0.0, 255.0) as u8;
                    px[1] = (cg * a + f32::from(px[1]) * inv).round().clamp(0.0, 255.0) as u8;
                    px[2] = (cb * a + f32::from(px[2]) * inv).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        ms_shape += tp.elapsed().as_millis();
        let tp = std::time::Instant::now();
        out.push(rgba_from_rgb(&canvas, width, height));
        ms_rgba += tp.elapsed().as_millis();
    }
    dbg_log(
        &format!(
            "合成阶段合计：背景取页 {ms_bg}ms / 区域扰动 {ms_region}ms / 主文字扰动 {ms_main}ms / 图形 {ms_shape}ms / RGBA 转换 {ms_rgba}ms"
        ),
        t_stage.elapsed().as_millis(),
    );
    Ok(out)
}


impl DefaultEngine {
    /// 带诊断的全分辨率渲染（导出用；`diagnostics.math` 是解析失败的公式列表）。
    pub fn render_pages_with_diag(
        &self,
        params: &HandwritingParams,
    ) -> Result<(Vec<RgbaImage>, RenderDiagnostics), EngineError> {
        let t0 = std::time::Instant::now();
        params.validate_with(false)?;
        let has_content = has_renderable_content(params);
        let font = load_font_if_needed(params, has_content)?;
        let background = Arc::new(Self::load_background(&params.background_path)?);
        dbg_log(
            &format!("字体+背景加载完成（背景 {}x{}）", background.width(), background.height()),
            t0.elapsed().as_millis(),
        );
        let first_w = background.width();
        let first_h = background.height();
        let bg_for_closure = Arc::clone(&background);
        // 背景页复用：同一路径只在首次出现时解码/缩放，之后克隆 Arc 共享。
        // 没有多页底图时所有页都是同一张纸，原来每页重新解码 24MP 背景；
        // 多页底图超出页数时复用最后一页，也命中这里的缓存。
        let last_page_bg: std::cell::RefCell<Option<(String, Arc<RgbImage>)>> =
            std::cell::RefCell::new(None);
        let page_background = move |index: usize| -> Result<Arc<RgbImage>, EngineError> {
            let path = Self::background_page_path(params, index);
            if index == 0 || path == params.background_path {
                return Ok(bg_for_closure.clone());
            }
            if let Some((cached_path, img)) = last_page_bg.borrow().as_ref() {
                if *cached_path == path {
                    return Ok(img.clone());
                }
            }
            let img = Self::load_background(&path)?;
            let img = Arc::new(Self::resize_to_size(img, first_w, first_h));
            *last_page_bg.borrow_mut() = Some((path, img.clone()));
            Ok(img)
        };
        let mut diag = RenderDiagnostics::default();
        let pages = generate_pages_with(
            params,
            font.as_ref(),
            self.seed,
            background,
            &page_background,
            &mut diag,
        )?;
        dbg_log(&format!("全部 {} 页渲染完成", pages.len()), t0.elapsed().as_millis());
        Ok((pages, diag))
    }
}

impl Engine for DefaultEngine {
    fn render_preview(&self, params: &HandwritingParams) -> Result<RgbaImage, EngineError> {
        params.validate_with(false)?;
        let pages = preview_pages_impl(self.seed, params)?;
        pages
            .into_iter()
            .next()
            .ok_or_else(|| EngineError::Image("未生成任何页面".into()))
    }

    fn render_pages(&self, params: &HandwritingParams) -> Result<Vec<RgbaImage>, EngineError> {
        self.render_pages_with_diag(params).map(|(pages, _)| pages)
    }

    fn save_all(&self, params: &HandwritingParams, out_dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
        std::fs::create_dir_all(out_dir)?;
        let pages = self.render_pages(params)?;
        // 按页并行编码 PNG（各页独立 buffer，保存顺序仍按 index 保证文件名稳定）
        let mut files: Vec<Option<PathBuf>> = vec![None; pages.len()];
        let out_dir = out_dir.to_path_buf();
        let mut first_err: Option<EngineError> = None;
        std::thread::scope(|s| {
            let handles: Vec<_> = pages
                .into_iter()
                .enumerate()
                .map(|(index, page)| {
                    let out_dir = &out_dir;
                    s.spawn(move || {
                        let path = out_dir.join(format!("{index}.png"));
                        page.save(&path)
                            .map_err(|e| EngineError::Image(format!("保存 {path:?} 失败：{e}")))?;
                        Ok::<PathBuf, EngineError>(path)
                    })
                })
                .collect();
            for (index, handle) in handles.into_iter().enumerate() {
                let result = match handle.join() {
                    Ok(result) => result,
                    Err(_) => {
                        Err(EngineError::Image(format!("保存 {index}.png 失败：线程异常")))
                    }
                };
                match result {
                    Ok(path) => files[index] = Some(path),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
        });
        if let Some(e) = first_err {
            return Err(e);
        }
        let files = files.into_iter().map(|p| p.unwrap()).collect::<Vec<_>>();
        if files.is_empty() {
            return Err(EngineError::Image("未生成任何图片".into()));
        }
        Ok(files)
    }
}

/// 是否存在可渲染内容（主文字 / 段落 / 非空区域文字）——决定是否需要加载主字体。
fn has_renderable_content(params: &HandwritingParams) -> bool {
    !params.text.trim().is_empty()
        || !params.paragraphs.is_empty()
        || params.regions.iter().any(|r| !r.text.trim().is_empty())
}

/// 有内容时加载主字体；纯背景预览允许 font_path 为空（一个字都不画）。
fn load_font_if_needed(
    params: &HandwritingParams,
    has_content: bool,
) -> Result<Option<FontFace>, EngineError> {
    if !has_content {
        return Ok(None);
    }
    let sdt = sdt_store_for(params)?;
    load_font_attached(&params.font_path, params.font_size, &sdt).map(Some)
}

/// 预览全页实现：降采样背景 + 等比缩放参数后走统一生成器。
fn preview_pages_impl(seed: u64, params: &HandwritingParams) -> Result<Vec<RgbaImage>, EngineError> {
    preview_pages_impl_with_diag(seed, params).map(|(pages, _)| pages)
}

/// 预览渲染 + 公式诊断（预览与导出共用同一段编排）。
fn preview_pages_impl_with_diag(
    seed: u64,
    params: &HandwritingParams,
) -> Result<(Vec<RgbaImage>, RenderDiagnostics), EngineError> {
    let t0 = std::time::Instant::now();
    params.validate_with(false)?;
    dbg_log(
        &format!(
            "参数校验通过（文本 {} 字 / 段落 {} 段 / 区域 {} 个）",
            params.text.chars().count(),
            params.paragraphs.len(),
            params.regions.len()
        ),
        t0.elapsed().as_millis(),
    );
    let font = load_font_if_needed(params, has_renderable_content(params))?;
    dbg_log("字体加载完成", t0.elapsed().as_millis());
    let (background, scaled) = DefaultEngine::load_background_for_preview(params)?;
    let (width, height) = (background.width() as usize, background.height() as usize);
    dbg_log(&format!("画布 {width}x{height}，开始排版"), t0.elapsed().as_millis());
    let background = Arc::new(background);
    let first_w = background.width();
    let first_h = background.height();
    let first_path = params.background_path.clone();
    let bg_for_closure = Arc::clone(&background);
    // 预览后续页与首页同纸时直接复用预览底图（已按预览尺寸缩放并缓存），
    // 避免每页重复解码整张背景再走慢速 Lanczos 缩放。
    let last_page_bg: std::cell::RefCell<Option<(String, Arc<RgbImage>)>> =
        std::cell::RefCell::new(None);
    let page_background = move |index: usize| -> Result<Arc<RgbImage>, EngineError> {
        let path = DefaultEngine::background_page_path(params, index);
        if index == 0 || path == first_path {
            return Ok(bg_for_closure.clone());
        }
        // 预览路径的后续文档页：加载原图后缩放到首页缩略图尺寸
        if let Some((cached_path, img)) = last_page_bg.borrow().as_ref() {
            if *cached_path == path {
                return Ok(img.clone());
            }
        }
        let img = DefaultEngine::load_background(&path)?;
        let img = Arc::new(DefaultEngine::resize_to_size(img, first_w, first_h));
        *last_page_bg.borrow_mut() = Some((path, img.clone()));
        Ok(img)
    };
    let mut diag = RenderDiagnostics::default();
    let pages = generate_pages_with(&scaled, font.as_ref(), seed, background, &page_background, &mut diag)?;
    dbg_log(&format!("预览渲染完成（共 {} 页）", pages.len()), t0.elapsed().as_millis());
    Ok((pages, diag))
}

/// 把 RGB 缓冲包装为 RGBA 图像（前景不透明）。
fn rgba_from_rgb(rgb: &[u8], width: usize, height: usize) -> RgbaImage {
    let mut buf = vec![255u8; rgb.len() / 3 * 4];
    for (dst, px) in buf.as_chunks_mut::<4>().0.iter_mut().zip(rgb.as_chunks::<3>().0) {
        dst[0] = px[0];
        dst[1] = px[1];
        dst[2] = px[2];
    }
    RgbaImage::from_raw(width as u32, height as u32, buf)
        .expect("RGB->RGBA 尺寸应一致")
}

/// 便捷入口：渲染预览并返回 RGBA 图像（供 GUI 调用）。
pub fn render_preview(params: &HandwritingParams, seed: u64) -> Result<RgbaImage, EngineError> {
    DefaultEngine::new(seed).render_preview(params)
}

/// 便捷入口：导出到目录（供 CLI 调用）。
pub fn export(params: &HandwritingParams, out_dir: &Path, seed: u64) -> Result<Vec<PathBuf>, EngineError> {
    DefaultEngine::new(seed).save_all(params, out_dir)
}

/// 读取背景图并识别稿纸格子（GUI / CLI 的「一键对齐格子」）。
///
/// 返回 `Ok(None)` 表示背景里没有成规模的方格（纯白纸、只有横线的信纸、
/// 花纹背景），此时应让用户手填格子参数而不是报错。
pub fn detect_grid_from_background(
    path: &str,
) -> Result<Option<grid::GridDetection>, EngineError> {
    let img = DefaultEngine::load_background(path)?;
    Ok(grid::detect_grid(&img))
}

/// 便捷入口：预览全部页（与 `render_preview` 同降采样路径，供 GUI 翻页显示）。
pub fn render_all_pages_preview(
    params: &HandwritingParams,
    seed: u64,
) -> Result<Vec<RgbaImage>, EngineError> {
    preview_pages_impl(seed, params)
}

/// 便捷入口：预览全部页 + 公式诊断（Tauri 的 `render_preview` 命令用）。
pub fn render_all_pages_preview_with_diag(
    params: &HandwritingParams,
    seed: u64,
) -> Result<(Vec<RgbaImage>, RenderDiagnostics), EngineError> {
    preview_pages_impl_with_diag(seed, params)
}

/// 便捷入口：导出 PDF（位图层方案，300 DPI）。
///
/// 复用 `render_pages` 全分辨率渲染，逐页嵌入位图；
/// 页物理尺寸 = 像素 @ 300 DPI（A4 扫描背景 2480×3508 → 恰好 A4 页）。
pub fn export_pdf(
    params: &HandwritingParams,
    out_path: &Path,
    seed: u64,
) -> Result<(), EngineError> {
    let pages = DefaultEngine::new(seed).render_pages(params)?;
    let mut doc = printpdf::PdfDocument::new("handwrite-sim");
    let mut pdf_pages = Vec::with_capacity(pages.len());
    for page in pages {
        let (w, h) = page.dimensions();
        let raw = printpdf::RawImage::from_dynamic_image(image::DynamicImage::ImageRgba8(page))
            .map_err(EngineError::Pdf)?;
        let id = doc.add_image(&raw);
        let ops = vec![printpdf::Op::UseXobject {
            id,
            transform: printpdf::XObjectTransform {
                dpi: Some(300.0),
                ..Default::default()
            },
        }];
        pdf_pages.push(printpdf::PdfPage::new(
            printpdf::Mm(w as f32 * 25.4 / 300.0),
            printpdf::Mm(h as f32 * 25.4 / 300.0),
            ops,
        ));
    }
    doc.with_pages(pdf_pages);
    let mut warnings = Vec::new();

    // 配置 PDF 保存选项：
    // 1. 禁用图片最大尺寸限制（默认 2MB），防止大图被 printpdf 内部的最近邻算法强行降采样导致画质严重受损（产生大量锯齿）
    // 2. 强制使用 Flate 无损压缩，既保证画质 100% 不受损，又能有效压缩 PDF 体积
    let image_opt = printpdf::ImageOptimizationOptions {
        max_image_size: None,
        auto_optimize: Some(false),
        format: Some(printpdf::ImageCompression::Flate),
        ..Default::default()
    };
    let save_options = printpdf::PdfSaveOptions {
        image_optimization: Some(image_opt),
        ..Default::default()
    };

    let bytes = doc.save(&save_options, &mut warnings);

    // 启用 PDF 图像插值滤波（抗锯齿），防止 PDF 阅读器中出现严重的像素锯齿
    let mut lopdf_doc = lopdf::Document::load_mem(&bytes)
        .map_err(|e| EngineError::Pdf(format!("解析 PDF 字节失败：{e}")))?;

    for object in lopdf_doc.objects.values_mut() {
        if let lopdf::Object::Stream(ref mut stream) = object {
            if let Ok(subtype) = stream.dict.get(b"Subtype") {
                if subtype == &lopdf::Object::Name(b"Image".to_vec()) {
                    stream.dict.set("Interpolate", lopdf::Object::Boolean(true));
                }
            }
        }
    }

    lopdf_doc.save(out_path)
        .map_err(|e| EngineError::Pdf(format!("写入 PDF 文件失败：{e}")))?;

    Ok(())
}

/// 预览专用：边界提示叠加（对齐 Python 版 `workers._bounds_overlay`）。
///
/// 非渲染区域（边距外）以 `color` 半透明着色（alpha 40），渲染区内侧画边距框线
/// （alpha 230，线宽 `max(2, w/900)`）。仅预览使用，导出不叠加。
pub fn overlay_bounds(img: &RgbaImage, params: &HandwritingParams, color: [u8; 3]) -> RgbaImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let key = bg_cache_key(&params.background_path);
    let src_w = if let Some(entry) = PREVIEW_BG_CACHE
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.get(&key).cloned())
    {
        entry.0
    } else {
        img.width()
    };
    let scaled = scaled_params_for(params, src_w);
    let left = scaled.left_margin.max(0.0) as usize;
    let top = scaled.top_margin.max(0.0) as usize;
    let right = (w as f32 - scaled.right_margin).max(0.0) as usize;
    let bottom = (h as f32 - scaled.bottom_margin).max(0.0) as usize;
    let (right, bottom) = (right.min(w), bottom.min(h));
    if right <= left || bottom <= top {
        return img.clone(); // 异常边距（渲染区为空）时原样返回
    }
    let mut out = img.clone();
    let raw = out.as_mut();
    let line_w = (2usize).max(w / 900);
    // 半透明合成（对齐 PIL alpha_composite 语义，alpha 通道保持不透明）
    let blend = |dst: &mut [u8], c: [u8; 3], a: u8| {
        let alpha = a as u32;
        dst[0] = ((dst[0] as u32 * (255 - alpha) + c[0] as u32 * alpha) / 255) as u8;
        dst[1] = ((dst[1] as u32 * (255 - alpha) + c[1] as u32 * alpha) / 255) as u8;
        dst[2] = ((dst[2] as u32 * (255 - alpha) + c[2] as u32 * alpha) / 255) as u8;
        dst[3] = 255;
    };
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let px = &mut raw[idx * 4..idx * 4 + 4];
            let in_inner = x >= left && y >= top && x < right && y < bottom;
            if !in_inner {
                blend(px, color, 40); // 非渲染区半透明着色
            }
            // 边距框线：紧贴渲染区内侧的四条边
            let on_border = (x >= left && x < right && (y < top + line_w || y >= bottom.saturating_sub(line_w)))
                || (y >= top && y < bottom && (x < left + line_w || x >= right.saturating_sub(line_w)));
            if on_border {
                blend(px, color, 230);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{Align, HandwritingRole, Paragraph, TextRegion, TextRun, TextRunStyle};
    use image::Rgb;
    use std::fs;


    fn system_fonts() -> Vec<PathBuf> {
        const CANDIDATES: &[&str] = &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
            r"C:\Windows\Fonts\simkai.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"/System/Library/Fonts/PingFang.ttc",
            r"/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ];
        CANDIDATES
            .iter()
            .map(|p| PathBuf::from(p.trim()))
            .filter(|p| p.is_file())
            .collect()
    }

    fn system_font() -> Option<PathBuf> {
        system_fonts().into_iter().next()
    }

    fn make_params(font: &Path, bg: &Path) -> HandwritingParams {
        HandwritingParams {
            text: "手写模拟器 Rust 引擎测试。".into(),
            font_path: font.to_string_lossy().into_owned(),
            background_path: bg.to_string_lossy().into_owned(),
            font_size: 30.0,
            line_spacing: 40.0,
            ..HandwritingParams::default()
        }
    }

    #[test]
    fn preview_matches_export_with_same_seed() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let params = make_params(&font, &bg);

        // 预览（渲染全部页的第一页语义 = render_pages 首页）
        let pages = DefaultEngine::new(42).render_pages(&params).unwrap();
        assert!(!pages.is_empty());
        assert_eq!(pages[0].width(), 400);
        assert_eq!(pages[0].height(), 300);

        // 导出（同 seed）应逐像素一致
        let out = dir.path().join("out");
        let files = DefaultEngine::new(42).save_all(&params, &out).unwrap();
        assert_eq!(files.len(), pages.len());
        for (path, page) in files.iter().zip(pages.iter()) {
            let saved = image::open(path).unwrap().to_rgba8();
            assert_eq!(saved.as_raw(), page.as_raw());
        }

        // 存在有效前景（黑字白底）
        let gray_min = pages[0]
            .as_raw()
            .as_chunks::<4>().0.iter()
            .map(|px| (px[0] as u16 + px[1] as u16 + px[2] as u16) / 3)
            .min()
            .unwrap();
        assert!(gray_min < 128, "应有深色前景：{gray_min}");

        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn paragraph_path_preview_matches_export_with_same_seed() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let mut params = make_params(&font, &bg);
        params.paragraphs = vec![
            Paragraph {
                text: "第一段文字，居中。".into(),
                align: Align::Center,
                first_line_indent: 40.0,
                font_family: None,
                runs: Vec::new(),
            },
            Paragraph {
                text: "第二段文字，右对齐。".into(),
                align: Align::Right,
                first_line_indent: 0.0,
                font_family: None,
                runs: Vec::new(),
            },
        ];
        params.text = String::new();

        let pages = DefaultEngine::new(42).render_pages(&params).unwrap();
        assert!(!pages.is_empty());
        let out = dir.path().join("out");
        let files = DefaultEngine::new(42).save_all(&params, &out).unwrap();
        assert_eq!(files.len(), pages.len());
        for (path, page) in files.iter().zip(pages.iter()) {
            let saved = image::open(path).unwrap().to_rgba8();
            assert_eq!(saved.as_raw(), page.as_raw());
        }
        assert!(
            pages[0].as_raw().as_chunks::<4>().0.iter().any(|px| (px[0] as u16 + px[1] as u16 + px[2] as u16) / 3 < 128),
            "段落路径应有深色前景"
        );
        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn render_preview_downsample_only_for_huge_background() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // 5000px 宽背景（> 4096 阈值）；背景高度需足够容纳一行，
        // 否则降采样后（scale≈0.82）首行超出可绘制区导致空白页
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(5000, 600);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let params = make_params(&font, &bg);
        let page = DefaultEngine::new(1).render_preview(&params).unwrap();
        // 降采样后预览输出缩略背景尺寸（PREVIEW_MAX_WIDTH 宽）
        assert_eq!(page.width(), PREVIEW_MAX_WIDTH, "降采样后预览应输出缩略背景尺寸");
        // 预览仍应正确渲染（有深色前景）
        let gray_min = page.as_raw().as_chunks::<4>().0.iter().map(|px| (px[0] as u16 + px[1] as u16 + px[2] as u16) / 3).min().unwrap();
        assert!(gray_min < 128, "降采样预览应有深色前景：{gray_min}");
        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn render_preview_no_downsample_for_normal_background() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // 1000px 宽背景（≤ PREVIEW_MAX_WIDTH 阈值）：不应降采样，输出应与背景同尺寸
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(1000, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let params = make_params(&font, &bg);
        let page = DefaultEngine::new(1).render_preview(&params).unwrap();
        assert_eq!(page.width(), 1000, "≤PREVIEW_MAX_WIDTH 背景不应降采样");
        assert_eq!(page.height(), 300);
        // 预览仍应正确渲染（有深色前景）
        let gray_min = page
            .as_raw()
            .as_chunks::<4>().0.iter()
            .map(|px| (px[0] as u16 + px[1] as u16 + px[2] as u16) / 3)
            .min()
            .unwrap();
        assert!(gray_min < 128, "预览应有深色前景：{gray_min}");
        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn render_preview_rejects_invalid_params() {
        // 纯背景预览合法后（require_text=false），默认参数在「无背景」处被拦下
        let params = HandwritingParams::default();
        assert!(matches!(
            render_preview(&params, 1),
            Err(EngineError::Params(ParamsError::NoBackground))
        ));
    }

    #[test]
    fn render_all_pages_preview_first_matches_render_preview() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 200);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        // 长文本：必然跨多页
        let mut params = make_params(&font, &bg);
        params.text = "这是第一页的内容，需要足够长才能触发换页。第二行继续。第三行再来一些。第四行补充。".into();
        params.font_size = 36.0;
        params.line_spacing = 40.0;

        let preview = render_preview(&params, 7).unwrap();
        let pages = render_all_pages_preview(&params, 7).unwrap();
        assert!(pages.len() >= 2, "长文本应产生多页，实际 {}", pages.len());
        assert_eq!(pages[0].as_raw(), preview.as_raw(), "首帧应与 render_preview 逐像素一致");
        for p in &pages {
            assert_eq!(p.dimensions(), preview.dimensions());
        }
        fs::remove_dir_all(dir.path()).ok();
    }

    /// 文本区过小（小背景 + 默认边距）时，多页循环必须终止而不是无限追加空白页。
    /// 回归：点击预览导致 GUI 卡死（渲染线程死循环）。
    #[test]
    fn render_pages_terminates_on_tiny_text_area() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        // 64x64 小背景：默认边距(30) + 行距(48) + 字号(36) 下文本区为空
        let mut img = RgbImage::new(64, 64);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let params = make_params(&font, &bg);
        // 不允许死循环：若死循环此处会挂起（配合 cargo test 超时观察）
        let pages = DefaultEngine::new(42).render_pages(&params);
        assert!(
            matches!(pages, Err(EngineError::TextAreaTooSmall)),
            "导出路径应明确报错而不是无限追加空白页，实际 {pages:?}"
        );

        let preview = render_all_pages_preview(&params, 42);
        assert!(
            matches!(preview, Err(EngineError::TextAreaTooSmall)),
            "预览路径应明确报错，实际 {preview:?}"
        );
        fs::remove_dir_all(dir.path()).ok();
    }

    /// 行距+字号为 0 时 layout_page 的 y 不再推进，必须被校验拦截。
    #[test]
    fn validate_rejects_zero_total_line_spacing() {
        let dir = tempfile::tempdir().unwrap();
        let font = dir.path().join("font.ttf");
        let bg = dir.path().join("bg.png");
        std::fs::write(&font, b"dummy").unwrap();
        std::fs::write(&bg, b"dummy").unwrap();
        let p = HandwritingParams {
            text: "你好".into(),
            font_path: font.to_string_lossy().into_owned(),
            background_path: bg.to_string_lossy().into_owned(),
            font_size: 0.0,
            line_spacing: 0.0,
            ..HandwritingParams::default()
        };
        assert!(matches!(p.validate(), Err(ParamsError::NoLineSpacing)));
    }

    /// 预览降采样必须等比缩放段落首行缩进：
    /// 未缩放时大背景预览中「2 字宽」缩进会显示为约 4 字宽（缩进像素值不随字号缩小）。
    #[test]
    fn scaled_params_scales_paragraph_first_line_indent() {
        let mut params = HandwritingParams {
            text: "你好".into(),
            font_size: 140.0,
            grid: Some(grid::GridLayout {
                x0: 332.0,
                y0: 100.0,
                cell_w: 178.0,
                row_step: 294.0,
                cell_h: 179.0,
                cols: 20,
                rows: 20,
                center: true,
            }),
            ..HandwritingParams::default()
        };
        params.paragraphs = vec![Paragraph {
            text: "第一段".into(),
            align: Align::Left,
            first_line_indent: 280.0, // 2 字宽（2 × font_size 140）
            font_family: None,
            runs: Vec::new(),
        }];
        // 背景宽 8192（> PREVIEW_MAX_WIDTH 4096）→ scale = 0.5
        let scaled = scaled_params_for(&params, 8192);
        assert_eq!(scaled.font_size, 70.0);
        let g = scaled.grid.expect("格子参数应保留");
        assert_eq!(
            (g.x0, g.y0, g.cell_w, g.row_step, g.cell_h),
            (166.0, 50.0, 89.0, 147.0, 89.5),
            "格子原点与格距必须随预览降采样等比缩放"
        );
        assert_eq!((g.cols, g.rows), (20, 20), "格数不随缩放变化");
        assert_eq!(
            scaled.paragraphs[0].first_line_indent, 140.0,
            "缩进应随字号等比缩放，保持 2 字宽"
        );
        // 未超阈值（常见 A4@300dpi 2480 宽也全分辨率预览）：不缩放
        let unscaled = scaled_params_for(&params, 2560);
        assert_eq!(unscaled.paragraphs[0].first_line_indent, 280.0);
        assert_eq!(unscaled.grid.unwrap().cell_w, 178.0);
    }

    #[test]
    fn grid_applies_to_paragraph_body_path() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(200, 200);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let mut params = make_params(&font, &bg);
        params.text.clear();
        params.font_size = 30.0;
        params.font_size_sigma = 0.0;
        params.paragraphs = vec![
            Paragraph {
                text: "永国".into(),
                ..Default::default()
            },
            Paragraph {
                text: "一".into(),
                ..Default::default()
            },
        ];
        params.grid = Some(grid::GridLayout {
            x0: 0.0,
            y0: 0.0,
            cell_w: 50.0,
            row_step: 60.0,
            cell_h: 50.0,
            cols: 2,
            rows: 3,
            center: true,
        });

        let with_grid = render_preview(&params, 7).unwrap();
        let mut without = params.clone();
        without.grid = None;
        let without_grid = render_preview(&without, 7).unwrap();
        assert_ne!(
            with_grid.as_raw(),
            without_grid.as_raw(),
            "段落正文（导入 docx/Markdown 走这里）应实际应用格子布局"
        );

        // 第一段两个字填满首行；第二段另起一行，落在第二行第一格。
        let ink = |x0: usize, y0: usize| -> usize {
            let mut n = 0;
            for y in y0..y0 + 50 {
                for x in x0..x0 + 50 {
                    if with_grid.get_pixel(x as u32, y as u32)[0] < 128 {
                        n += 1;
                    }
                }
            }
            n
        };
        assert!(ink(0, 0) > 0 && ink(50, 0) > 0, "「永国」应落在第 1 行两格");
        assert!(ink(0, 60) > 0, "第二段「一」应另起一行落在第 2 行第 1 格");
        assert_eq!(ink(50, 60), 0, "第 2 行第 2 格应为空");
    }

    #[test]
    fn overlay_bounds_tints_outside_and_draws_border() {
        let mut img = RgbaImage::new(120, 100);
        for px in img.pixels_mut() {
            *px = image::Rgba([255, 255, 255, 255]);
        }
        let params = HandwritingParams {
            left_margin: 10.0,
            top_margin: 10.0,
            right_margin: 10.0,
            bottom_margin: 10.0,
            ..HandwritingParams::default()
        };
        let out = overlay_bounds(&img, &params, [0, 200, 0]);
        let raw = out.as_raw();
        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 120 + x) * 4;
            [raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]
        };
        // 非渲染区（边距外）浅着色：alpha 40 → 绿色分量略升
        let corner = px(3, 3);
        assert!(corner[1] > 240, "边距外应被浅着色：{corner:?}");
        // 渲染区中心保持白色
        let center = px(60, 50);
        assert_eq!(center, [255, 255, 255, 255], "渲染区应保持原色");
        // 边框线强着色：alpha 230 → 更接近提示色（绿色分量明显低于浅着色区）
        let border = px(60, 10);
        assert!(border[1] < 220, "边框线应强着色：{border:?}");
        assert!(corner[1] > border[1], "边框线应比边距外更接近提示色");
        // alpha 通道保持不透明
        assert_eq!(out.as_raw()[3], 255);
    }

    #[test]
    fn export_pdf_produces_valid_multipage_pdf() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 200);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let mut params = make_params(&font, &bg);
        params.text = "这是第一页的内容，需要足够长才能触发换页。第二行继续。第三行再来一些。第四行补充。".into();
        params.font_size = 36.0;
        params.line_spacing = 40.0;

        let pages = DefaultEngine::new(7).render_pages(&params).unwrap();
        assert!(pages.len() >= 2, "长文本应产生多页，实际 {}", pages.len());

        let out = dir.path().join("out.pdf");
        export_pdf(&params, &out, 7).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.starts_with(b"%PDF-"), "应以 %PDF- 开头");
        assert!(bytes.len() > 1000, "PDF 应包含图像数据");

        // 用 printpdf 读回验证页数与页尺寸
        let mut warnings = Vec::new();
        let doc = printpdf::PdfDocument::parse(&bytes, &printpdf::PdfParseOptions::default(), &mut warnings)
            .unwrap_or_else(|e| panic!("PDF 解析失败：{e}"));
        assert_eq!(doc.page_count(), pages.len(), "PDF 页数应与 render_pages 一致");

        // 验证生成的 PDF 中所有 image 对象的 Interpolate 都被设为 true，且尺寸未被压缩降采样
        let lopdf_doc = lopdf::Document::load_mem(&bytes).unwrap();
        let mut image_count = 0;
        let (w, h) = pages[0].dimensions();
        for object in lopdf_doc.objects.values() {
            if let lopdf::Object::Stream(ref stream) = object {
                if let Ok(subtype) = stream.dict.get(b"Subtype") {
                    if subtype == &lopdf::Object::Name(b"Image".to_vec()) {
                        image_count += 1;
                        let interpolate = stream.dict.get(b"Interpolate").unwrap();
                        assert_eq!(interpolate, &lopdf::Object::Boolean(true), "图像的 Interpolate 标志应为 true");
                        
                        let width = stream.dict.get(b"Width").unwrap().as_i64().unwrap();
                        let height = stream.dict.get(b"Height").unwrap().as_i64().unwrap();
                        assert_eq!(width, w as i64, "图像宽度应与原始页面宽度一致");
                        assert_eq!(height, h as i64, "图像高度应与原始页面高度一致");
                    }
                }
            }
        }
        assert!(image_count > 0, "PDF 应包含至少一个图像对象");

        // 页物理尺寸 ≈ 像素 @ 300 DPI。printpdf 0.12 的 PdfPage 无 width/height
        // 字段，页尺寸在 media_box: Rect 中，单位 Pt（1/72 英寸）
        let (w, h) = pages[0].dimensions();
        let page = doc.pages.first().expect("至少一页");
        let expect_w_pt = w as f32 * 72.0 / 300.0;
        let expect_h_pt = h as f32 * 72.0 / 300.0;
        assert!(
            (page.media_box.width.0 - expect_w_pt).abs() < 0.1,
            "页宽 {} vs {expect_w_pt}",
            page.media_box.width.0
        );
        assert!(
            (page.media_box.height.0 - expect_h_pt).abs() < 0.1,
            "页高 {} vs {expect_h_pt}",
            page.media_box.height.0
        );
        fs::remove_dir_all(dir.path()).ok();
    }

    // =====================================================================
    // 框选文字区域（对应 Python 版 tests/test_regions.py）
    // =====================================================================

    /// 白底黑字的墨迹掩码。
    fn region_ink_mask(page: &RgbaImage) -> Vec<bool> {
        page.as_raw()
            .as_chunks::<4>().0.iter()
            .map(|px| ((px[0] as u16 + px[1] as u16 + px[2] as u16) / 3) < 128)
            .collect()
    }

    /// 统计矩形区域内的墨迹像素数。
    fn inner_ink(ink: &[bool], w: usize, x: usize, y: usize, rw: usize, rh: usize) -> usize {
        let mut count = 0;
        for yy in y..(y + rh) {
            for xx in x..(x + rw) {
                if ink[yy * w + xx] {
                    count += 1;
                }
            }
        }
        count
    }

    fn region_test_params(font: &Path, dir: &tempfile::TempDir) -> HandwritingParams {
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();
        HandwritingParams {
            text: String::new(),
            font_path: font.to_string_lossy().into_owned(),
            background_path: bg.to_string_lossy().into_owned(),
            font_size: 30.0,
            line_spacing: 40.0,
            word_spacing: 5.0,
            ..HandwritingParams::default()
        }
    }

    #[test]
    fn printed_region_ink_near_box() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let params = region_test_params(&font, &dir);
        let (bx, by, bw, bh) = (60usize, 50usize, 200usize, 120usize);
        let mut p = params;
        p.regions = vec![TextRegion {
            x: bx as i32, y: by as i32, w: bw as i32, h: bh as i32,
            text: "打印体测试文字".into(), printed: true, ..TextRegion::default()
        }];
        let image = DefaultEngine::new(7).render_preview(&p).unwrap();
        let ink = region_ink_mask(&image);
        assert!(ink.iter().any(|&b| b));
        let slack = (p.font_size * 2.0) as usize;
        let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        for (i, &v) in ink.iter().enumerate() {
            if v {
                let (x, y) = (i % 400, i / 400);
                min_x = min_x.min(x); max_x = max_x.max(x);
                min_y = min_y.min(y); max_y = max_y.max(y);
            }
        }
        assert!(min_x + slack >= bx && min_y + slack >= by, "墨迹不应远离矩形左上：{min_x},{min_y}");
        assert!(max_x <= bx + bw + slack && max_y <= by + bh + slack, "墨迹不应溢出矩形太远");
        assert!(inner_ink(&ink, 400, bx, by, bw, bh) > 0, "墨迹应与矩形相交");
    }

    #[test]
    fn region_ink_effects_render_without_panic() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 40,
            y: 40,
            w: 260,
            h: 160,
            text: "墨迹后处理测试".into(),
            ..TextRegion::default()
        }];
        params.ink.enabled = true;
        params.ink.elasticity = 1.0;
        params.ink.density_jitter = 0.2;
        params.ink.dry_brush_probability = 1.0;
        params.ink.dry_brush_min_opacity = 0.5;
        let pages = render_all_pages_preview(&params, 3).unwrap();
        assert!(!pages.is_empty());
        assert!(region_ink_mask(&pages[0]).iter().any(|&b| b), "区域墨迹后处理应仍有墨迹");
    }

    #[test]
    fn handwritten_region_renders() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200, text: "手写体区域内容".into(), ..TextRegion::default()
        }];
        let image = render_preview(&params, 42).unwrap();
        assert!(region_ink_mask(&image).iter().any(|&b| b), "手写体区域应有前景");
    }

    #[test]
    fn region_align_changes_layout() {
        // 同 seed 同文本：居中区域与左对齐区域的墨迹水平质心应明显不同
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let ink_centroid_x = |align: i32| -> f32 {
            let mut params = region_test_params(&font, &dir);
            params.regions = vec![TextRegion {
                x: 40, y: 40, w: 300, h: 120, text: "对齐测试".into(),
                align, ..TextRegion::default()
            }];
            let img = render_preview(&params, 42).unwrap();
            let mask = region_ink_mask(&img);
            let (mut sum, mut n) = (0.0f64, 0usize);
            for (i, &b) in mask.iter().enumerate() {
                if b { sum += (i % 400) as f64; n += 1; }
            }
            assert!(n > 0, "应有墨迹");
            (sum / n as f64) as f32
        };
        let left = ink_centroid_x(0);
        let center = ink_centroid_x(1);
        assert!(
            (center - left).abs() > 10.0,
            "居中与左对齐的墨迹质心应不同：left={left} center={center}"
        );
    }

    #[test]
    fn region_multi_paragraph_alignment() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200,
            text: "你好\n张三".into(),
            paragraphs: vec![
                Paragraph { text: "你好".into(), align: Align::Center, first_line_indent: 0.0, font_family: None, runs: Vec::new() },
                Paragraph { text: "张三".into(), align: Align::Right, first_line_indent: 0.0, font_family: None, runs: Vec::new() },
            ],
            ..TextRegion::default()
        }];
        let img = render_preview(&params, 42).unwrap();
        assert!(region_ink_mask(&img).iter().any(|&b| b), "多段区域应成功渲染");
    }

    #[test]
    fn region_overrides_change_output() {
        // 同 seed 下，设置了覆盖项（字距/颜色/错字率）的区域输出应与默认不同；
        // 打印体 + 扰动覆盖应保持零扰动语义（与不带覆盖的打印体一致）。
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();

        let mut base = region_test_params(&font, &dir);
        base.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200, text: "覆盖测试文字内容".into(),
            font_size: 28, ..TextRegion::default()
        }];
        let base_img = render_preview(&base, 42).unwrap();

        let mut overridden = region_test_params(&font, &dir);
        overridden.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200, text: "覆盖测试文字内容".into(),
            font_size: 28,
            word_spacing: Some(24.0),
            line_spacing: Some(64.0),
            perturb_theta_sigma: Some(0.3),
            miswrite_rate: Some(0.5),
            fill: Some([200, 30, 30]),
            ..TextRegion::default()
        }];
        let over_img = render_preview(&overridden, 42).unwrap();

        assert_ne!(
            base_img.as_raw(), over_img.as_raw(),
            "设置覆盖项后渲染结果应当不同"
        );

        // 打印体忽略扰动类覆盖：带扰动覆盖的打印体 == 不带覆盖的打印体
        let mut printed_plain = region_test_params(&font, &dir);
        printed_plain.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200, text: "打印体覆盖".into(),
            printed: true, font_size: 28, ..TextRegion::default()
        }];
        let mut printed_overridden = region_test_params(&font, &dir);
        printed_overridden.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 200, text: "打印体覆盖".into(),
            printed: true, font_size: 28,
            perturb_theta_sigma: Some(0.5),
            miswrite_rate: Some(0.9),
            ..TextRegion::default()
        }];
        assert_eq!(
            render_preview(&printed_plain, 42).unwrap().as_raw(),
            render_preview(&printed_overridden, 42).unwrap().as_raw(),
            "打印体应忽略扰动/错字类覆盖项"
        );
    }

    #[test]
    fn region_and_main_text_coexist() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.text = "这是主文字，铺满页面边距区域。".repeat(10);
        let (bx, by, bw, bh) = (150usize, 100usize, 160usize, 90usize);
        params.regions = vec![TextRegion {
            x: bx as i32, y: by as i32, w: bw as i32, h: bh as i32,
            text: "区域文字".into(), printed: true, ..TextRegion::default()
        }];
        let image = render_preview(&params, 42).unwrap();
        let ink = region_ink_mask(&image);
        assert!(inner_ink(&ink, 400, bx, by, bw, bh) > 0, "区域内应有墨迹");
        // 区域外左上角应有主文字墨迹（首行基线在 top_margin + line_spacing ≈ 70）
        assert!(inner_ink(&ink, 400, 31, 71, 109, 29) > 0, "区域外应有主文字墨迹");
    }

    #[test]
    fn region_overflow_does_not_create_extra_pages() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        let (bx, by, bw, bh) = (50usize, 40usize, 180usize, 80usize);
        params.regions = vec![TextRegion {
            x: bx as i32, y: by as i32, w: bw as i32, h: bh as i32,
            text: "很长的一段区域文字。".repeat(30),
            ..TextRegion::default()
        }];
        let pages = render_all_pages_preview(&params, 7).unwrap();
        assert_eq!(pages.len(), 1, "超出的区域文字直接截断，不应创建额外页面");
        let ink = region_ink_mask(&pages[0]);
        assert!(inner_ink(&ink, 400, bx, by, bw, bh) > 0, "第一页框内应有墨迹");
    }

    #[test]
    fn region_margin_shifts_text() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut p1 = region_test_params(&font, &dir);
        p1.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 100, text: "边距测试文本".into(),
            margin_left: Some(0.0), ..TextRegion::default()
        }];
        let img1 = render_preview(&p1, 42).unwrap();
        let mut p2 = region_test_params(&font, &dir);
        p2.regions = vec![TextRegion {
            x: 40, y: 40, w: 300, h: 100, text: "边距测试文本".into(),
            margin_left: Some(50.0), ..TextRegion::default()
        }];
        let img2 = render_preview(&p2, 42).unwrap();
        let m1 = region_ink_mask(&img1);
        let m2 = region_ink_mask(&img2);
        assert_ne!(m1, m2, "设置左边距后墨迹分布应发生改变");
    }

    #[test]
    fn region_same_seed_preview_matches_export() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.text = "主文字内容。".repeat(20);
        params.regions = vec![
            TextRegion { x: 30, y: 30, w: 200, h: 100, text: "区域一".into(), ..TextRegion::default() },
            TextRegion {
                x: 240, y: 150, w: 130, h: 110, text: "区域二".into(),
                printed: true, font_size: 24, ..TextRegion::default()
            },
        ];
        let preview_pages = render_all_pages_preview(&params, 99).unwrap();
        let out = dir.path().join("export");
        let files = DefaultEngine::new(99).save_all(&params, &out).unwrap();
        assert_eq!(files.len(), preview_pages.len());
        for (path, page) in files.iter().zip(preview_pages.iter()) {
            let saved = image::open(path).unwrap().to_rgba8();
            assert_eq!(saved.as_raw(), page.as_raw(), "同 seed 预览与导出应逐像素一致");
        }
    }

    #[test]
    fn region_only_passes_validation() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 10, y: 10, w: 100, h: 60, text: "仅区域".into(), ..TextRegion::default()
        }];
        assert!(params.validate_with(true).is_ok(), "只有区域没有主文字也应通过校验");
    }

    #[test]
    fn region_missing_font_fails_validation() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 10, y: 10, w: 100, h: 60, text: "字".into(),
            font_path: dir.path().join("nope.ttf").to_string_lossy().into_owned(),
            ..TextRegion::default()
        }];
        assert!(matches!(
            params.validate_with(true),
            Err(ParamsError::RegionFontMissing { .. })
        ));
    }

    #[test]
    fn region_bad_rect_and_page_fail_validation() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut p = region_test_params(&font, &dir);
        p.regions = vec![TextRegion {
            x: 10, y: 10, w: 0, h: 60, text: "字".into(), ..TextRegion::default()
        }];
        assert!(matches!(p.validate_with(true), Err(ParamsError::RegionSize { index: 1 })));
        p.regions = vec![TextRegion {
            x: 10, y: 10, w: 100, h: 60, text: "字".into(), page: 0, ..TextRegion::default()
        }];
        assert!(matches!(p.validate_with(true), Err(ParamsError::RegionPage { index: 1 })));
    }

    #[test]
    fn region_on_requested_page() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        let box1 = (40usize, 40usize, 220usize, 100usize);
        let box2 = (200usize, 150usize, 170usize, 110usize);
        params.regions = vec![
            TextRegion {
                x: box1.0 as i32, y: box1.1 as i32, w: box1.2 as i32, h: box1.3 as i32,
                text: "第一页区域".into(), printed: true, ..TextRegion::default()
            },
            TextRegion {
                x: box2.0 as i32, y: box2.1 as i32, w: box2.2 as i32, h: box2.3 as i32,
                text: "第二页区域".into(), printed: true, page: 2, ..TextRegion::default()
            },
        ];
        let pages = render_all_pages_preview(&params, 7).unwrap();
        assert!(pages.len() >= 2);
        let ink0 = region_ink_mask(&pages[0]);
        let ink1 = region_ink_mask(&pages[1]);
        assert!(inner_ink(&ink0, 400, box1.0, box1.1, box1.2, box1.3) > 0, "第一页区域应出现在第一页");
        assert_eq!(inner_ink(&ink0, 400, box2.0, box2.1, box2.2, box2.3), 0, "第二页区域不应提前出现");
        assert!(inner_ink(&ink1, 400, box2.0, box2.1, box2.2, box2.3) > 0, "第二页区域应出现在第二页");
        assert_eq!(inner_ink(&ink1, 400, box1.0, box1.1, box1.2, box1.3), 0, "第一页单页区域不应延续");
    }

    #[test]
    fn region_empty_text_skipped() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![
            TextRegion { x: 10, y: 10, w: 100, h: 60, text: "   ".into(), ..TextRegion::default() },
            TextRegion { x: 10, y: 100, w: 100, h: 100, text: "有效区域".into(), ..TextRegion::default() },
        ];
        let image = render_preview(&params, 42).unwrap();
        assert!(region_ink_mask(&image).iter().any(|&b| b));
    }

    #[test]
    fn region_clamped_to_page() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.regions = vec![
            TextRegion { x: 350, y: 250, w: 200, h: 150, text: "越界区域".into(), ..TextRegion::default() },
            TextRegion { x: 0, y: 0, w: 5000, h: 5000, text: "超大区域".into(), ..TextRegion::default() },
        ];
        let image = render_preview(&params, 42).unwrap();
        assert_eq!((image.width(), image.height()), (400, 300), "越界区域应被钳制不崩溃");
    }

    /// 纯背景预览：无文字、无区域时输出空白背景页而不是报「未输入文字」。
    #[test]
    fn pure_background_preview_allowed() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let params = region_test_params(&font, &dir);
        let pages = render_all_pages_preview(&params, 42).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!((pages[0].width(), pages[0].height()), (400, 300));
        // 无墨迹
        assert!(pages[0].as_raw().as_chunks::<4>().0.iter().all(|px| px[0] == 255));
    }

    /// 多页文档背景：background_pages 提供逐页底图，主文字只占首页，
    /// 其余页输出纯背景便于翻页浏览后再框选；尺寸不同的页面被统一缩放。
    #[test]
    fn multi_page_backgrounds_rendered_as_tail_pages() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let bg1 = dir.path().join("doc_0.png");
        let bg2 = dir.path().join("doc_1.png");
        let mut img1 = RgbImage::new(400, 300);
        for px in img1.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img1.save(&bg1).unwrap();
        // 第二页尺寸故意不同：应被统一缩放到首页尺寸
        let mut img2 = RgbImage::new(800, 600);
        for px in img2.pixels_mut() {
            *px = Rgb([250, 250, 250]);
        }
        img2.save(&bg2).unwrap();

        let mut params = region_test_params(&font, &dir);
        params.background_path = bg1.to_string_lossy().into_owned();
        params.background_pages = vec![
            bg1.to_string_lossy().into_owned(),
            bg2.to_string_lossy().into_owned(),
        ];
        params.text = "首页文字。".into();
        let pages = render_all_pages_preview(&params, 7).unwrap();
        assert_eq!(pages.len(), 2, "文档底图第二页也应输出，实际 {} 页", pages.len());
        assert_eq!((pages[1].width(), pages[1].height()), (400, 300), "第二页应统一到首页尺寸");
        // 第二页应是纯背景（浅色），没有黑字
        let ink1 = region_ink_mask(&pages[1]);
        assert!(!ink1.iter().any(|&b| b), "第二页应为纯背景无墨迹");
    }

    /// 单张背景（background_pages 为空）跨多页时，后续页应复用首页的预览底图，
    /// 而不是每页重新解码原图再做一次慢速缩放；复用后两页背景像素应一致。
    #[test]
    fn preview_tail_pages_reuse_first_background() {
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg_gradient.png");
        let (w, h) = (4200u32, 600u32);
        let mut img = RgbImage::new(w, h);
        for (x, _y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 251) as u8, (x % 241) as u8, (x % 239) as u8]);
        }
        img.save(&bg).unwrap();

        let mut params = HandwritingParams {
            background_path: bg.to_string_lossy().into_owned(),
            math_enabled: false,
            ..Default::default()
        };
        // 第 2 页放一个图形，强制生成两页；无文字 → 未覆盖区域都是纯背景。
        let mut shape = crate::core::shapes::ShapeSpec::new(
            crate::core::shapes::ShapeKind::Rect,
            100.0,
            100.0,
            80.0,
            60.0,
        );
        shape.page = 2;
        params.shapes = vec![shape];

        let pages = render_all_pages_preview(&params, 7).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].dimensions(), pages[1].dimensions());
        let (pw, ph) = (pages[0].width() as usize, pages[0].height() as usize);
        assert_eq!(pw, PREVIEW_MAX_WIDTH as usize, "超大背景预览应降采样");
        // 只比较底部（远离第 2 页图形包围盒）的背景像素。
        for y in (ph * 2 / 3)..ph {
            let row = &pages[0].as_raw()[y * pw * 4..(y + 1) * pw * 4];
            let row1 = &pages[1].as_raw()[y * pw * 4..(y + 1) * pw * 4];
            assert_eq!(row, row1, "第 {y} 行背景应与首页逐像素一致");
        }
    }

    #[test]
    fn ink_effects_change_handwriting_output() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();
        let mut params = make_params(&font, &bg);
        let plain = render_preview(&params, 42).unwrap().into_raw();
        params.ink.enabled = true;
        params.ink.elasticity = 1.0;
        params.ink.density_jitter = 0.3;
        params.ink.dry_brush_probability = 1.0;
        params.ink.dry_brush_min_opacity = 0.5;
        let inked = render_preview(&params, 42).unwrap().into_raw();
        assert_ne!(plain, inked, "开启墨迹后处理应改变手写层输出");
    }

    #[test]
    fn ink_effects_skip_printed_layers() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();
        let mut params = make_params(&font, &bg);
        params.text.clear();
        params.paragraphs = vec![Paragraph {
            text: String::new(),
            runs: vec![TextRun::new(
                "打印体不参与墨迹后处理",
                TextRunStyle { role_id: 1, printed: true, ..Default::default() },
            )],
            ..Default::default()
        }];
        let plain = render_preview(&params, 42).unwrap().into_raw();
        params.ink.enabled = true;
        params.ink.elasticity = 1.0;
        params.ink.density_jitter = 0.3;
        params.ink.dry_brush_probability = 1.0;
        params.ink.dry_brush_min_opacity = 0.4;
        let inked = render_preview(&params, 42).unwrap().into_raw();
        assert_eq!(plain, inked, "打印体层不应被墨迹后处理改动");
    }

    #[test]
    fn sdt_pack_renders_covered_char_and_falls_back_to_font() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        // 轨迹包目录：只包含「一」的一条横线
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let rows = [
            [0.0f32, 0.0, 0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 0.0, 1.0],
        ];
        let header = format!(
            "{{'descr': '<f4', 'fortran_order': False, 'shape': ({}, 5), }}",
            rows.len()
        );
        let mut npy = Vec::new();
        npy.extend_from_slice(b"\x93NUMPY");
        npy.extend_from_slice(&[1u8, 0]);
        npy.extend_from_slice(&(header.len() as u16).to_le_bytes());
        npy.extend_from_slice(header.as_bytes());
        for row in &rows {
            for v in row {
                npy.extend_from_slice(&v.to_le_bytes());
            }
        }
        std::fs::write(pack.join("4e00.npy"), npy).unwrap();

        let mut base = make_params(&font, &bg);
        base.text = "一A".into();
        base.math_enabled = false;
        let base_img = render_preview(&base, 11).unwrap();

        let mut on = base.clone();
        on.sdt_enabled = true;
        on.sdt_pack_path = pack.to_string_lossy().into_owned();
        let on_img = render_preview(&on, 11).unwrap();
        assert_ne!(base_img.as_raw(), on_img.as_raw(), "SDT 应改变覆盖字符的笔迹");

        // 未覆盖字符（二）与拉丁字母应回退字体：同 seed 与纯字体输出逐像素一致
        let mut fallback_base = base.clone();
        fallback_base.text = "二A".into();
        let fb_base = render_preview(&fallback_base, 11).unwrap();
        let mut fallback_on = on.clone();
        fallback_on.text = "二A".into();
        let fb_on = render_preview(&fallback_on, 11).unwrap();
        assert_eq!(fb_base.as_raw(), fb_on.as_raw(), "未覆盖字符应回退字体");
    }

    #[test]
    fn empty_sdt_pack_path_uses_bundled_pack() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let bg = dir.path().join("bg.png");
        let mut img = RgbImage::new(400, 300);
        for px in img.pixels_mut() {
            *px = Rgb([255, 255, 255]);
        }
        img.save(&bg).unwrap();

        let mut base = make_params(&font, &bg);
        base.text = "永A".into();
        base.math_enabled = false;
        base.validate().expect("开启内置轨迹包前应通过校验");
        let base_img = render_preview(&base, 11).unwrap();

        let mut on = base.clone();
        on.sdt_enabled = true;
        on.sdt_pack_path = "   ".into();
        on.validate().expect("空轨迹包路径应回退内置包并通过校验");
        let on_img = render_preview(&on, 11).unwrap();
        assert_ne!(
            base_img.as_raw(),
            on_img.as_raw(),
            "空路径启用 SDT 时应使用内置轨迹包改变汉字笔迹"
        );
    }

    #[test]
    fn sdt_does_not_override_printed_region() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        // 仅包含「一」的轨迹包
        let rows = [
            [0.0f32, 0.0, 0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 0.0, 1.0],
        ];
        let header = format!(
            "{{'descr': '<f4', 'fortran_order': False, 'shape': ({}, 5), }}",
            rows.len()
        );
        let mut npy = Vec::new();
        npy.extend_from_slice(b"\x93NUMPY");
        npy.extend_from_slice(&[1u8, 0]);
        npy.extend_from_slice(&(header.len() as u16).to_le_bytes());
        npy.extend_from_slice(header.as_bytes());
        for row in &rows {
            for v in row {
                npy.extend_from_slice(&v.to_le_bytes());
            }
        }
        std::fs::write(pack.join("4e00.npy"), npy).unwrap();

        let mut params = region_test_params(&font, &dir);
        params.regions = vec![TextRegion {
            x: 40,
            y: 40,
            w: 260,
            h: 160,
            text: "一".into(),
            printed: true,
            ..TextRegion::default()
        }];
        let plain = render_preview(&params, 5).unwrap().into_raw();
        params.sdt_enabled = true;
        params.sdt_pack_path = pack.to_string_lossy().into_owned();
        let with_sdt = render_preview(&params, 5).unwrap().into_raw();
        assert_eq!(plain, with_sdt, "打印体区域应保持字体轮廓，不被 SDT 替换");
    }

    #[test]
    fn test_render_mixed_runs_printed_zero_jitter_and_colors() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.font_size = 28.0;
        params.line_spacing = 40.0;
        params.paragraphs = vec![Paragraph {
            text: String::new(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: vec![
                TextRun::new(
                    "印刷标题：",
                    TextRunStyle {
                        role_id: 1,
                        printed: true,
                        fill: Some([0, 0, 0]),
                        ..Default::default()
                    },
                ),
                TextRun::new(
                    "手写答案内容",
                    TextRunStyle {
                        role_id: 0,
                        printed: false,
                        fill: Some([0, 0, 255]),
                        ..Default::default()
                    },
                ),
            ],
        }];

        // 使用两个不同 seed 渲染
        let page1 = DefaultEngine::new(1).render_preview(&params).unwrap();
        let page2 = DefaultEngine::new(2).render_preview(&params).unwrap();

        let raw1 = page1.as_raw();
        let raw2 = page2.as_raw();

        // 提取两张图上的黑色像素（印刷体）
        let black_pixels1: Vec<usize> = raw1
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 0 { Some(idx) } else { None })
            .collect();
        let black_pixels2: Vec<usize> = raw2
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 0 { Some(idx) } else { None })
            .collect();

        assert!(!black_pixels1.is_empty(), "应存在印刷黑字");
        assert_eq!(
            black_pixels1, black_pixels2,
            "印刷体在不同 seed 下应具有完全一致的零抖动/零位移像素坐标！"
        );

        // 提取两张图上的蓝色像素（手写体）
        let blue_pixels1: Vec<usize> = raw1
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 255 { Some(idx) } else { None })
            .collect();
        let blue_pixels2: Vec<usize> = raw2
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 255 { Some(idx) } else { None })
            .collect();

        assert!(!blue_pixels1.is_empty(), "应存在手写蓝字");
        assert_ne!(
            blue_pixels1, blue_pixels2,
            "手写体在不同 seed 下应受到随机笔画扰动，像素坐标应当不同！"
        );
    }

    #[test]
    fn test_multi_role_rendering_with_custom_fonts_and_colors() {
        let Some(font) = system_font() else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&font, &dir);
        params.font_size = 28.0;
        params.line_spacing = 40.0;
        params.roles = vec![
            crate::core::models::HandwritingRole {
                id: 1,
                name: "印刷体".into(),
                font_path: font.to_string_lossy().into_owned(),
                printed: true,
                font_size: Some(28.0),
                fill: Some([0, 0, 0]),
                ..Default::default()
            },
            crate::core::models::HandwritingRole {
                id: 2,
                name: "红笔批注".into(),
                font_path: font.to_string_lossy().into_owned(),
                printed: false,
                font_size: Some(24.0),
                fill: Some([255, 0, 0]),
                ..Default::default()
            },
        ];
        params.paragraphs = vec![Paragraph {
            text: String::new(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: vec![
                TextRun::new("【题目】", TextRunStyle { role_id: 1, ..Default::default() }),
                TextRun::new("优秀回答", TextRunStyle { role_id: 0, fill: Some([0, 0, 255]), ..Default::default() }),
                TextRun::new("（批注：满分）", TextRunStyle { role_id: 2, ..Default::default() }),
            ],
        }];

        let page = DefaultEngine::new(42).render_preview(&params).unwrap();
        let raw = page.as_raw();

        let has_black = raw.as_chunks::<4>().0.iter().any(|px| px[0] == 0 && px[1] == 0 && px[2] == 0);
        let has_blue = raw.as_chunks::<4>().0.iter().any(|px| px[0] == 0 && px[1] == 0 && px[2] == 255);
        let has_red = raw.as_chunks::<4>().0.iter().any(|px| px[0] == 255 && px[1] == 0 && px[2] == 0);

        assert!(has_black, "应渲染黑色印刷体");
        assert!(has_blue, "应渲染蓝色手写体");
        assert!(has_red, "应渲染红色批注");
    }

    #[test]
    fn test_multi_printed_fonts_in_mixed_mode() {
        let fonts = system_fonts();
        if fonts.is_empty() {
            return;
        }
        let font_a = fonts[0].to_string_lossy().into_owned();
        let font_b = if fonts.len() > 1 {
            fonts[1].to_string_lossy().into_owned()
        } else {
            fonts[0].to_string_lossy().into_owned()
        };
        let font_hand = fonts[0].to_string_lossy().into_owned();

        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&fonts[0], &dir);
        params.font_path = font_hand;
        params.font_size = 28.0;
        params.line_spacing = 40.0;
        params.word_spacing = 5.0;
        params.perturb_x_sigma = 1.0;
        params.perturb_y_sigma = 1.0;

        params.paragraphs = vec![Paragraph {
            text: String::new(),
            align: Align::Left,
            first_line_indent: 0.0,
            font_family: None,
            runs: vec![
                TextRun::new(
                    "【印刷标题】",
                    TextRunStyle {
                        font_path: Some(font_a),
                        printed: true,
                        role_id: 1,
                        fill: Some([0, 0, 0]),
                        ..Default::default()
                    },
                ),
                TextRun::new(
                    "说明文字：",
                    TextRunStyle {
                        font_path: Some(font_b),
                        printed: true,
                        role_id: 1,
                        fill: Some([100, 100, 100]),
                        ..Default::default()
                    },
                ),
                TextRun::new(
                    "手写动态扰动内容",
                    TextRunStyle {
                        font_path: None,
                        printed: false,
                        role_id: 0,
                        fill: Some([0, 0, 255]),
                        ..Default::default()
                    },
                ),
            ],
        }];

        // 验证排版与渲染无错误
        let page1 = DefaultEngine::new(10).render_preview(&params).expect("应成功渲染页面1");
        let page2 = DefaultEngine::new(20).render_preview(&params).expect("应成功渲染页面2");

        let raw1 = page1.as_raw();
        let raw2 = page2.as_raw();

        // 验证黑字（Run 1）、灰字（Run 2）和蓝字（Run 3）均有像素
        let has_black = raw1.as_chunks::<4>().0.iter().any(|px| px[0] == 0 && px[1] == 0 && px[2] == 0);
        let has_gray = raw1.as_chunks::<4>().0.iter().any(|px| px[0] == 100 && px[1] == 100 && px[2] == 100);
        let has_blue = raw1.as_chunks::<4>().0.iter().any(|px| px[0] == 0 && px[1] == 0 && px[2] == 255);

        assert!(has_black, "应渲染黑色印刷体 Run 1");
        assert!(has_gray, "应渲染灰色印刷体 Run 2");
        assert!(has_blue, "应渲染蓝色手写体 Run 3");

        // 验证印刷体零扰动（同坐标），手写体存在扰动
        let black_px1: Vec<usize> = raw1
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 0 { Some(idx) } else { None })
            .collect();
        let black_px2: Vec<usize> = raw2
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 0 { Some(idx) } else { None })
            .collect();
        assert_eq!(black_px1, black_px2, "印刷标题 Run 1 跨 seed 应保持零扰动像素一致");

        let gray_px1: Vec<usize> = raw1
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 100 && px[1] == 100 && px[2] == 100 { Some(idx) } else { None })
            .collect();
        let gray_px2: Vec<usize> = raw2
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 100 && px[1] == 100 && px[2] == 100 { Some(idx) } else { None })
            .collect();
        assert_eq!(gray_px1, gray_px2, "印刷说明 Run 2 跨 seed 应保持零扰动像素一致");

        let blue_px1: Vec<usize> = raw1
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 255 { Some(idx) } else { None })
            .collect();
        let blue_px2: Vec<usize> = raw2
            .as_chunks::<4>().0.iter()
            .enumerate()
            .filter_map(|(idx, px)| if px[0] == 0 && px[1] == 0 && px[2] == 255 { Some(idx) } else { None })
            .collect();
        assert_ne!(blue_px1, blue_px2, "手写体 Run 3 跨 seed 应受扰动影响具有不同像素坐标");
    }

    #[test]
    fn test_region_inherits_role_attributes() {
        let fonts = system_fonts();
        if fonts.is_empty() {
            return;
        }
        let role_font = fonts[0].to_string_lossy().into_owned();
        let main_font = if fonts.len() > 1 {
            fonts[1].to_string_lossy().into_owned()
        } else {
            fonts[0].to_string_lossy().into_owned()
        };

        let dir = tempfile::tempdir().unwrap();
        let mut params = region_test_params(&fonts[0], &dir);
        params.font_path = main_font;
        params.fill = [0, 0, 0];
        params.roles = vec![HandwritingRole {
            id: 2,
            name: "高亮角色2".into(),
            highlight: Some("yellow".into()),
            font_path: role_font.clone(),
            printed: false,
            font_size: Some(26.0),
            fill: Some([255, 0, 0]),
            word_spacing: Some(5.0),
            line_spacing: Some(30.0),
            ..Default::default()
        }];

        let region = TextRegion {
            x: 10,
            y: 10,
            w: 200,
            h: 40,
            text: "继承测试".into(),
            role_id: 2,
            font_path: String::new(), // 未显式指定字体，应继承 role.font_path
            fill: None, // 未显式指定颜色，应继承 role.fill
            font_size: 0, // 未显式指定字号，应继承 role.font_size
            ..Default::default()
        };

        let local_params = DefaultEngine::region_local_params(&params, &region);
        assert_eq!(local_params.font_path, role_font);
        assert_eq!(local_params.fill, [255, 0, 0]);
        assert_eq!(local_params.font_size, 26.0);
        assert_eq!(local_params.word_spacing, 5.0);
        assert_eq!(local_params.line_spacing, 30.0);
    }

    // ---- 公式（LaTeX）----

    fn math_test_bg(dir: &tempfile::TempDir) -> PathBuf {
        let bg = dir.path().join("bg.png");
        image::RgbImage::from_pixel(600, 400, image::Rgb([255, 255, 255]))
            .save(&bg)
            .unwrap();
        bg
    }

    /// 正文里的公式：能排出墨迹；写错的公式只产生诊断，不影响整页渲染。
    #[test]
    fn math_text_renders_and_reports_diagnostics() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = r"已知 $a^2+b^2=c^2$，写错一个 $\frac{a}$ 结束。".into();
        let (pages, diag) = DefaultEngine::new(7).render_pages_with_diag(&params).unwrap();
        assert_eq!(pages.len(), 1);
        assert!(
            pages[0].pixels().any(|p| p.0[0] < 200),
            "公式应产生墨迹"
        );
        assert_eq!(diag.math.len(), 1, "只有一处公式写错");
        assert!(diag.math[0].message.contains("花括号"), "{}", diag.math[0].message);
        assert!(diag.math[0].src.contains("frac"));
    }

    /// 关掉公式开关：`$` 是普通字符，不产生诊断，渲染照常。
    #[test]
    fn math_disabled_keeps_dollars_as_text() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = r"成本 $a^2+b^2$ 元".into();
        params.math_enabled = false;
        let (pages, diag) = DefaultEngine::new(7).render_pages_with_diag(&params).unwrap();
        assert!(!pages.is_empty());
        assert!(diag.math.is_empty(), "开关关闭时不应识别公式");
    }

    /// 文字区域里的公式：区域内出现墨迹（区域走的是单页裁剪路径）。
    #[test]
    fn region_formula_renders_inside_box() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = String::new();
        params.regions = vec![TextRegion {
            x: 40,
            y: 40,
            w: 500,
            h: 200,
            text: r"区域公式：$\frac{a}{b} + \sqrt{x}$".into(),
            ..Default::default()
        }];
        let (pages, diag) = DefaultEngine::new(7).render_pages_with_diag(&params).unwrap();
        assert!(diag.math.is_empty(), "{:?}", diag.math);
        let page = &pages[0];
        let ink = page
            .pixels()
            .filter(|p| p.0[0] < 200)
            .count();
        assert!(ink > 50, "区域内应排出公式墨迹，实际 {ink} 像素");
    }

    /// 含公式时：导出（save_all）与内存渲染逐像素一致（PNG / PDF 与预览同源的保证）。
    #[test]
    fn math_export_matches_render() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = r"求根公式 $x = \frac{-b \pm \sqrt{b^2-4ac}}{2a}$ 结束。".into();
        let pages = DefaultEngine::new(42).render_pages(&params).unwrap();
        let out = dir.path().join("out");
        let files = DefaultEngine::new(42).save_all(&params, &out).unwrap();
        assert_eq!(files.len(), pages.len());
        for (path, page) in files.iter().zip(pages.iter()) {
            let saved = image::open(path).unwrap().to_rgba8();
            assert_eq!(saved.as_raw(), page.as_raw());
        }
    }

    /// 含公式的区域：测量出的所需高度应大于被公式撑破的原盒高。
    #[test]
    fn measure_regions_reports_formula_height() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = String::new();
        params.regions = vec![
            TextRegion {
                x: 40,
                y: 40,
                w: 500,
                h: 40,
                text: r"区域公式：$\frac{a}{b} + \sqrt{x^2+y^2}$".into(),
                ..Default::default()
            },
            TextRegion {
                x: 40,
                y: 200,
                w: 500,
                h: 60,
                text: "普通文字区域，不需要撑高。".into(),
                ..Default::default()
            },
        ];
        let list = DefaultEngine::new(7).measure_region_heights(&params).unwrap();
        assert_eq!(list.len(), 1, "只有含公式的区域需要测量：{list:?}");
        assert_eq!(list[0].0, 0);
        assert!(list[0].1 > 40.0, "分式应把区域撑高：{}", list[0].1);

        // 关掉公式识别后不再测量（也不需要撑高）
        params.math_enabled = false;
        assert!(DefaultEngine::new(7)
            .measure_region_heights(&params)
            .unwrap()
            .is_empty());
    }

    /// 公式不消耗排版随机数：同一 seed 两次渲染结果完全一致。
    #[test]
    fn math_render_is_deterministic() {        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bg = math_test_bg(&dir);
        let mut params = make_params(&font, &bg);
        params.text = r"$x = \frac{-b \pm \sqrt{b^2-4ac}}{2a}$ 与文字".into();
        let a = DefaultEngine::new(99).render_pages(&params).unwrap();
        let b = DefaultEngine::new(99).render_pages(&params).unwrap();
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.as_raw(), y.as_raw(), "同 seed 两次渲染应完全一致");
        }
    }
}
