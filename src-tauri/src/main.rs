//! 手写模拟器桌面端（Tauri 2）。
//!
//! 职责边界：Vue 前端持有全部表单状态（含逐段编辑器与框选区域），
//! 本层只做三件事——参数转换校验、后台渲染/导出（core 引擎）、文件 IO。
//! 预览图以 PNG 写入应用缓存目录，经 asset 协议流式回给 WebView，
//! 避免 base64 经 JSON IPC 的体积膨胀。
//!
//! 渲染代次守卫由前端实现（请求序号，只采纳最新一次结果）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod updater;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use handwrite_sim::core::{doc_render, docx_io, engine, markdown_io, models, presets};
use handwrite_sim_api::{params, system_fonts};
use params::UiParams;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

/// 全局状态：随机种子计数器（每次预览 +1，导出复用当前值——对齐 Slint 版语义）。
struct AppState {
    seed: AtomicU64,
}

fn now_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PngPage {
    /// PNG 绝对路径（前端经 convertFileSrc 转 asset URL 显示）
    path: String,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresetItem {
    name: String,
    path: String,
}

/// `render_preview` 的返回：预览页 + 公式诊断（诊断不阻断渲染）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewOutput {
    pages: Vec<PngPage>,
    /// 无法识别的公式（前端在顶部提示"有 N 处公式无法识别"）
    warnings: Vec<models::MathDiagnostic>,
}

/// UiParams → 引擎参数 + 校验（纯背景预览合法，对齐原 collect_params 行为）。
fn checked_params(p: &UiParams) -> Result<models::HandwritingParams, String> {
    handwrite_sim_api::checked_params(p)
}

/// 应用缓存目录（预览页 PNG / 文档底图共用根）：`%LOCALAPPDATA%/<identifier>/cache`。
/// 与 tauri.conf.json 的 assetProtocol scope 保持一致。
fn cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("cache");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// 渲染串行锁：render_preview 会清空并重写 cache 下的 preview-* 文件，
/// 命令改为线程池执行后可能与并发的上一轮渲染互相删除对方刚写入的文件
static RENDER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// 文档导入串行锁：pdfium 绑定与 Word/PowerShell 转换同一时间只应有一个实例在跑，
/// 保持此前主线程串行执行时的行为
static IMPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 文档底图缓存目录（doc_render 的逐页 PNG 输出）。
fn doc_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("doc_bg");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// 资产根目录（预设/背景扫描基准）：
/// 便携模式 = exe 旁（存在 presets/ 即认定）；开发模式回退仓库根。
fn assets_root() -> PathBuf {
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        if dir.join("presets").is_dir() {
            return dir;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// 渲染全部预览页并落盘 PNG。返回页面路径数组供 <img> 显示。
/// async（线程池执行）：整页渲染耗时百毫秒级，同步执行会卡住 WebView 主线程。
#[tauri::command(async)]
fn render_preview(
    app: AppHandle,
    state: State<'_, AppState>,
    params: UiParams,
) -> Result<PreviewOutput, String> {
    let _render_guard = RENDER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hp = checked_params(&params)?;
    let seed = state.seed.fetch_add(1, Ordering::SeqCst) + 1;
    let t0 = std::time::Instant::now();
    let (mut pages, diag) =
        engine::render_all_pages_preview_with_diag(&hp, seed).map_err(|e| e.to_string())?;
    if params.bounds_visible {
        let color = models::parse_color(params.bounds_color.trim()).unwrap_or([76, 166, 166]);
        for page in pages.iter_mut() {
            *page = engine::overlay_bounds(page, &hp, color);
        }
    }

    let dir = cache_dir(&app)?;
    // 清理上一轮预览残留（本轮会写入全新的一组 preview-*）
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("preview-") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    // 多页 PNG 并行编码：各页独立 buffer，输出顺序仍按页索引稳定。
    // 4096×5783 级预览每页编码约 0.15s，19 页串行近 3s；并行后按核数摊薄。
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(pages.len().max(1));
    let pages_ref = &pages;
    let dir_ref = &dir;
    let mut slots: Vec<Option<PngPage>> = (0..pages.len()).map(|_| None).collect();
    let mut save_err: Option<String> = None;
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                s.spawn(move || {
                    let mut results = Vec::new();
                    for i in (worker..pages_ref.len()).step_by(workers) {
                        let page = &pages_ref[i];
                        let path = dir_ref.join(format!("preview-{seed}-{i}.png"));
                        let result = page.save(&path).map_err(|e| e.to_string()).map(|()| {
                            PngPage {
                                path: path.to_string_lossy().into_owned(),
                                width: page.width(),
                                height: page.height(),
                            }
                        });
                        results.push((i, result));
                    }
                    results
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(results) => {
                    for (i, result) in results {
                        match result {
                            Ok(page) => slots[i] = Some(page),
                            Err(e) => {
                                if save_err.is_none() {
                                    save_err = Some(e);
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    if save_err.is_none() {
                        save_err = Some("保存预览图失败：编码线程异常".into());
                    }
                }
            }
        }
    });
    if let Some(e) = save_err {
        return Err(e);
    }
    let out: Vec<PngPage> = slots.into_iter().map(|p| p.unwrap()).collect();

    let w = pages.first().map(|p| p.width()).unwrap_or(0);
    let h = pages.first().map(|p| p.height()).unwrap_or(0);
    eprintln!(
        "[GUI] 预览完成：{:.0}ms（{} 页，{w}x{h}，seed={seed}，公式诊断 {} 条）",
        t0.elapsed().as_secs_f64() * 1000.0,
        pages.len(),
        diag.math.len(),
    );
    Ok(PreviewOutput {
        pages: out,
        warnings: diag.math,
    })
}

/// 全分辨率批量导出 PNG（0.png、1.png…）。目录由前端对话框选定后传入。
/// async（线程池执行）：导出耗时较长，同步执行会卡住 WebView 主线程。
#[tauri::command(async)]
fn export_files(
    state: State<'_, AppState>,
    params: UiParams,
    dir: String,
) -> Result<Vec<String>, String> {
    let hp = checked_params(&params)?;
    let seed = state.seed.load(Ordering::SeqCst);
    let files = engine::export(&hp, Path::new(dir.trim()), seed).map_err(|e| e.to_string())?;
    Ok(files
        .iter()
        .map(|f| f.to_string_lossy().into_owned())
        .collect())
}

/// 导出 300 DPI 位图层 PDF。保存路径由前端对话框选定后传入。
/// async（线程池执行）：导出耗时较长，同步执行会卡住 WebView 主线程。
#[tauri::command(async)]
fn export_pdf(state: State<'_, AppState>, params: UiParams, path: String) -> Result<(), String> {
    let hp = checked_params(&params)?;
    let seed = state.seed.load(Ordering::SeqCst);
    engine::export_pdf(&hp, Path::new(path.trim()), seed).map_err(|e| e.to_string())
}

/// 公式对话框的入参。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FormulaPreviewArgs {
    /// LaTeX 源码（不含定界符）
    src: String,
    /// true = 独立公式（Display 样式）
    display: bool,
    font_path: String,
    font_size: f32,
    /// 墨水颜色 #RRGGBB
    fill: String,
}

/// 区域自动撑高的测量结果。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegionMeasure {
    index: usize,
    needed_h: f32,
}

/// 公式预览的纯渲染部分（不落盘，便于单测）：单条 LaTeX → 白底 RGBA 图。
fn render_formula_image(args: &FormulaPreviewArgs) -> Result<image::RgbaImage, String> {
    let font_path = args.font_path.trim();
    if font_path.is_empty() || !Path::new(font_path).is_file() {
        return Err("请先在「字迹」里选择手写字体".to_string());
    }
    let face = handwrite_sim::core::font::FontFace::load(Path::new(font_path), args.font_size)?;
    let (w, h, mask, _notes) = handwrite_sim::core::math_render::render_source_mask(
        &args.src,
        args.display,
        &face,
        args.font_size,
        false,
    )
    .map_err(|e| handwrite_sim::core::math_render::friendly_error(&e))?;
    let fill = models::parse_color(args.fill.trim()).unwrap_or([0, 0, 0]);
    let mut img = image::RgbaImage::from_pixel(
        w as u32,
        h as u32,
        image::Rgba([255, 255, 255, 255]),
    );
    for (idx, &on) in mask.iter().enumerate() {
        if on {
            let (x, y) = ((idx % w) as u32, (idx / w) as u32);
            img.put_pixel(x, y, image::Rgba([fill[0], fill[1], fill[2], 255]));
        }
    }
    Ok(img)
}

/// 公式对话框的实时预览：单条公式 → 白底 PNG（缓存目录，经 asset 协议显示）。
/// async：Rust 端排版 + 绘制约 1~3ms，但连续输入会高频调用，放在线程池里更稳。
#[tauri::command(async)]
fn render_formula_preview(app: AppHandle, args: FormulaPreviewArgs) -> Result<PngPage, String> {
    let img = render_formula_image(&args)?;
    let (w, h) = img.dimensions();
    let dir = cache_dir(&app)?;
    let path = dir.join("formula-preview.png");
    img.save(&path).map_err(|e| e.to_string())?;
    Ok(PngPage {
        path: path.to_string_lossy().into_owned(),
        width: w,
        height: h,
    })
}

/// 每个含公式区域"内容实际需要的高度"（px，区域坐标系）。前端据此自动撑高区域。
#[tauri::command(async)]
fn measure_regions(
    state: State<'_, AppState>,
    params: UiParams,
) -> Result<Vec<RegionMeasure>, String> {
    let hp = checked_params(&params)?;
    let eng = engine::DefaultEngine::new(state.seed.load(Ordering::SeqCst));
    let list = eng
        .measure_region_heights(&hp)
        .map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .map(|(index, needed_h)| RegionMeasure { index, needed_h })
        .collect())
}

/// 导入 docx：解析段落文本 + 对齐 + 首行缩进 + 富文本 Runs 与主字体名。
/// async（线程池执行）：zip/XML 解析大文档时耗时明显，避免卡 UI。
#[tauri::command(async)]
fn import_docx(path: String, font_size: f32) -> Result<params::DocxImportOutput, String> {
    let (paras, math_report) = docx_io::load_paragraphs_with_report(Path::new(path.trim()), font_size)
        .map_err(|e| format!("导入 docx 失败：{e}"))?;
    let doc_font_family = docx_io::detect_doc_font_family(&paras);
    let paragraphs = paras
        .iter()
        .map(|p| params::UiParagraph::from_paragraph_with_font_size(p, font_size))
        .collect();
    Ok(params::DocxImportOutput {
        paragraphs,
        doc_font_family,
        math_report,
    })
}

/// 导入 Markdown：解析为与 UiParams 同构的段落（标题/列表/表格/公式/图片占位）。
/// async（线程池执行）：大文档解析可能耗时，避免卡 WebView 主线程。
#[tauri::command(async)]
fn import_markdown(
    path: String,
    font_size: f32,
) -> Result<params::MarkdownImportOutput, String> {
    let font_size = if font_size.is_finite() && font_size > 0.0 {
        font_size.max(1.0)
    } else {
        36.0
    };
    let imported = markdown_io::load_paragraphs(Path::new(path.trim()), font_size)
        .map_err(|e| format!("导入 Markdown 失败：{e}"))?;
    let paragraphs = imported
        .paragraphs
        .iter()
        .map(|p| params::UiParagraph::from_paragraph_with_font_size(p, font_size))
        .collect();
    Ok(params::MarkdownImportOutput {
        paragraphs,
        warnings: imported.warnings,
    })
}

/// 导入 PDF/DOCX 文档底图：后台栅格化为 200 DPI 逐页 PNG，可选是否自动识别提取 TextRegion 区域列表。
/// async（线程池执行）：docx 需经 Word/PowerShell 转 PDF（最长可达数分钟），
/// 同步执行会一直冻结整个窗口；串行锁保持同一时间只有一个导入在跑。
#[tauri::command(async)]
fn import_document(
    app: AppHandle,
    path: String,
    extract_regions: Option<bool>,
) -> Result<params::DocumentImportResult, String> {
    let _import_guard = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out_dir = doc_cache_dir(&app)?;
    let extract = extract_regions.unwrap_or(true);
    let doc_path = Path::new(path.trim());
    // 底图导入只提示不转换：公式仍以印刷体留在页面上。
    let omml_count = if doc_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("docx"))
    {
        docx_io::count_omml_formulas(doc_path).unwrap_or(0)
    } else {
        0
    };
    let (pages, regions) = doc_render::document_to_page_images_opt(
        doc_path,
        &out_dir,
        200,
        extract,
    )
    .map_err(|e| format!("导入文档失败：{e}"))?;
    let page_strings = pages.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    let ui_regions = regions.iter().map(params::UiRegion::from).collect();
    Ok(params::DocumentImportResult {
        pages: page_strings,
        regions: ui_regions,
        omml_count,
    })
}

/// 扫描资产根 presets/ 目录（exe 旁或仓库根），按文件名排序。
#[tauri::command]
fn list_presets() -> Vec<PresetItem> {
    let mut items: Vec<PresetItem> = Vec::new();
    let preset_dir = assets_root().join("presets");
    if let Ok(rd) = std::fs::read_dir(&preset_dir) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().map(|e| e == "json").unwrap_or(false))
            .collect();
        files.sort();
        for f in files {
            let name = f
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            items.push(PresetItem {
                name,
                path: f.to_string_lossy().into_owned(),
            });
        }
    }
    items
}

/// 载入预设：解析 JSON v2（兼容 Python 版），回填全部前端字段。
#[tauri::command]
fn load_preset(path: String) -> Result<UiParams, String> {
    let hp = presets::load(Path::new(path.trim())).map_err(|e| format!("载入失败：{e}"))?;
    Ok(UiParams::from_handwriting_params(&hp))
}

/// 保存预设到任意位置（JSON v2，路径转便携相对路径）。
#[tauri::command]
fn save_preset(params: UiParams, path: String) -> Result<(), String> {
    let hp = params
        .to_handwriting_params()
        .map_err(|e| format!("参数错误：{e}"))?;
    presets::save(&hp, Path::new(path.trim())).map_err(|e| format!("保存失败：{e}"))
}

/// 预设默认保存目录（对话框起始位置）。
#[tauri::command]
fn default_preset_dir() -> String {
    assets_root().join("presets").to_string_lossy().into_owned()
}

/// 路径存在性检查（区域打印字体校验等，对齐 Python 版 _on_region_selected）。
#[tauri::command]
fn path_exists(path: String) -> bool {
    !path.trim().is_empty() && Path::new(path.trim()).is_file()
}

/// 读取图片尺寸（只读文件头不完整解码）。返回 [宽, 高]；失败返回 null。
///
/// 供前端做框选坐标换算（背景原始像素 ↔ 显示像素）。
/// 不走 asset 协议：用户可选任意磁盘路径的背景，不受 assetProtocol scope 限制。
#[tauri::command]
fn image_dimensions(path: String) -> Option<[u32; 2]> {
    if path.trim().is_empty() {
        return None;
    }
    image::ImageReader::open(path.trim())
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .map(|(w, h)| [w, h])
}

/// 便携版 WebView2 固定运行时（Fixed Runtime）探测：
/// 若 exe 同目录存在 `WebView2` / `WebView2Runtime` / `Microsoft.WebView2.*` 等
/// 包含 `msedgewebview2.exe` 的子目录，则设为 `WEBVIEW2_BROWSER_EXECUTABLE_FOLDER`，
/// 使 wry/WebView2 优先加载该目录而非系统安装版，实现“解压即用、离线可用”。
/// 参考：Tauri `fixedVersion` 模式 + Microsoft Fixed Runtime 文档。
fn init_webview2_fixed_runtime() {
    let exe_dir = match std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        Some(d) => d,
        None => return,
    };
    // 候选目录名（与 CI 打包脚本一致）
    const CANDIDATES: &[&str] = &[
        "WebView2",
        "WebView2Runtime",
        "msedgewebview2",
        "Microsoft.WebView2.FixedVersionRuntime.128.0.2739.54.x64",
    ];
    for name in CANDIDATES {
        let cand = exe_dir.join(name);
        if cand.join("msedgewebview2.exe").exists()
            || cand.join("msedge.dll").exists()
            || cand.join("EBWebView").exists()
        {
            // WEBVIEW2_BROWSER_EXECUTABLE_FOLDER 需指向包含 msedgewebview2.exe 的目录
            std::env::set_var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER", &cand);
            eprintln!("[WebView2] 使用便携固定运行时: {}", cand.display());
            return;
        }
    }
    // 兜底：遍历 exe 同目录一级子目录，任意包含 msedgewebview2.exe 即视为运行时
    if let Ok(rd) = std::fs::read_dir(&exe_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("msedgewebview2.exe").exists() {
                std::env::set_var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER", &p);
                eprintln!("[WebView2] 使用便携固定运行时: {}", p.display());
                return;
            }
        }
    }
}

/// 检查 GitHub 最新 Release 版本
#[tauri::command]
fn check_for_updates(current_version: String) -> Result<updater::UpdateInfo, String> {
    updater::check_updates(&current_version)
}

/// 分块下载更新包
#[tauri::command]
fn download_update(
    app: AppHandle,
    url: String,
    file_name: Option<String>,
) -> Result<String, String> {
    updater::download_update(&app, &url, file_name)
}

/// 应用便携版覆盖更新并自动重启
#[tauri::command]
fn apply_portable_update(new_file_path: String) -> Result<(), String> {
    updater::apply_portable_update_and_restart(&new_file_path)
}

/// 使用系统默认浏览器打开 URL
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    updater::open_url_in_browser(&url)
}

/// 获取系统当前原生深浅色主题（Windows / macOS / Linux）
#[tauri::command]
fn get_system_theme(app: AppHandle) -> String {
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(theme) = win.theme() {
            return match theme {
                tauri::Theme::Dark => "dark".to_string(),
                tauri::Theme::Light => "light".to_string(),
                _ => "light".to_string(),
            };
        }
    }
    "light".to_string()
}

/// 获取系统已安装字体列表
/// async（线程池执行）：遍历系统字体目录在大字体库机器上可达数百毫秒，
/// 同步执行每次打开字体选择器都会冻结 UI。
#[tauri::command(async)]
fn list_system_fonts() -> Vec<system_fonts::SystemFontItem> {
    system_fonts::list_system_fonts()
}

/// 识别背景稿纸的格子（「按背景识别格子」按钮）。`None` = 没识别到方格。
/// async（线程池执行）：25MP 级稿纸解码 + 扫描需数百毫秒，不能卡 WebView 主线程。
#[tauri::command(async)]
fn detect_grid(
    background_path: String,
) -> Result<Option<handwrite_sim::core::grid::GridDetection>, String> {
    engine::detect_grid_from_background(&background_path).map_err(|e| e.to_string())
}

pub fn run() {
    init_webview2_fixed_runtime();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            seed: AtomicU64::new(now_seed()),
        })
        .invoke_handler(tauri::generate_handler![
            render_preview,
            render_formula_preview,
            measure_regions,
            export_files,
            export_pdf,
            import_docx,
            import_document,
            list_presets,
            load_preset,
            save_preset,
            default_preset_dir,
            path_exists,
            image_dimensions,
            check_for_updates,
            download_update,
            apply_portable_update,
            open_url,
            get_system_theme,
            list_system_fonts,
            detect_grid,
            import_markdown
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::ThemeChanged(theme) = event {
                let theme_str = match theme {
                    tauri::Theme::Dark => "dark",
                    tauri::Theme::Light => "light",
                    _ => "light",
                };
                let _ = window.emit("system-theme-changed", theme_str);
            }
        })
        // 页面真正加载完成后再显示窗口：dev 冷启动时 Vite 还在编译模块，
        // 提前显示只会让用户对着白屏等（对齐官方 splashscreen 模式）。
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                if let Some(win) = webview.app_handle().get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("手写模拟器启动失败");
}

fn main() {
    run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_font() -> Option<PathBuf> {
        [
            r"C:\Windows\Fonts\simkai.ttf",
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    }

    /// 公式对话框预览：能出图、有墨色像素。
    #[test]
    fn formula_preview_image_renders_ink() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let args = FormulaPreviewArgs {
            src: r"\frac{a}{b} + \sqrt{x^2-4ac}".into(),
            display: true,
            font_path: font.to_string_lossy().into_owned(),
            font_size: 32.0,
            fill: "#112233".into(),
        };
        let img = render_formula_image(&args).expect("预览应成功");
        assert!(img.width() > 20 && img.height() > 10, "{}x{}", img.width(), img.height());
        assert!(
            img.pixels().any(|p| p.0[0] < 200),
            "预览应有墨色像素"
        );
    }

    /// 写错的公式：返回中文原因（对话框即时错误提示用）。
    #[test]
    fn formula_preview_reports_parse_error() {
        let Some(font) = system_font() else {
            eprintln!("跳过：未找到系统 CJK 字体");
            return;
        };
        let args = FormulaPreviewArgs {
            src: r"\frac{a}".into(),
            display: false,
            font_path: font.to_string_lossy().into_owned(),
            font_size: 32.0,
            fill: "#000000".into(),
        };
        let err = render_formula_image(&args).unwrap_err();
        assert!(err.contains("花括号"), "{err}");
    }
}
