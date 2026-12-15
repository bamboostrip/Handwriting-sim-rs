//! Agent / CLI 共用的无状态操作层。
//!
//! 每个入口（MCP 服务、CLI）都只是薄包装：参数解析 → [`FilePolicy`] 权限检查 →
//! 现有 core 引擎 → 结构化结果。这里不复制任何笔迹/排版逻辑。
//!
//! 设计约定：
//! - 无状态：每次调用带完整参数与显式输出路径；
//! - 最小权限：读写都必须落在 `--allow-read` / `--allow-write` 指定的根目录内，
//!   默认不覆盖已有文件；
//! - 错误是给人看的字符串（CLI 打到 stderr，MCP 放进 `isError` 结果）。

use std::path::{Path, PathBuf};

use handwrite_sim::core::{doc_render, docx_io, engine, markdown_io, models};
use serde::Serialize;

use crate::checked_params;
use crate::params::{self, DocxImportOutput, MarkdownImportOutput, UiParams, UiRegion};
use crate::system_fonts::{self, SystemFontItem};

// ---------------------------------------------------------------- 权限

/// 文件访问策略：读写都必须落在显式授权的根目录内。
#[derive(Debug, Clone)]
pub struct FilePolicy {
    read_roots: Vec<PathBuf>,
    write_roots: Vec<PathBuf>,
    overwrite: bool,
}

impl FilePolicy {
    /// 根目录会先规范化（读根必须存在；写根不存在时自动创建）。
    pub fn new(read_roots: Vec<PathBuf>, write_roots: Vec<PathBuf>, overwrite: bool) -> Result<Self, String> {
        let mut reads = Vec::new();
        for root in read_roots {
            let canon =
                std::fs::canonicalize(&root).map_err(|e| format!("读取根目录不可用 {root:?}：{e}"))?;
            reads.push(canon);
        }
        let mut writes = Vec::new();
        for root in write_roots {
            std::fs::create_dir_all(&root).map_err(|e| format!("创建写入根目录失败 {root:?}：{e}"))?;
            let canon =
                std::fs::canonicalize(&root).map_err(|e| format!("写入根目录不可用 {root:?}：{e}"))?;
            writes.push(canon);
        }
        Ok(Self {
            read_roots: reads,
            write_roots: writes,
            overwrite,
        })
    }

    /// 没给任何根目录时，读写都限制在当前工作目录（最常见的本地用法）。
    pub fn with_cwd_default(
        read_roots: Vec<PathBuf>,
        write_roots: Vec<PathBuf>,
        overwrite: bool,
    ) -> Result<Self, String> {
        if read_roots.is_empty() && write_roots.is_empty() {
            let cwd = std::env::current_dir().map_err(|e| format!("无法获取当前目录：{e}"))?;
            return Self::new(vec![cwd.clone()], vec![cwd], overwrite);
        }
        Self::new(read_roots, write_roots, overwrite)
    }

    pub fn overwrite(&self) -> bool {
        self.overwrite
    }

    /// 校验可读路径：必须存在，且规范化后落在读根内。
    pub fn read_path(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("路径为空".to_string());
        }
        let path = Path::new(raw);
        let canon = std::fs::canonicalize(path).map_err(|e| format!("无法访问 {raw}：{e}"))?;
        if !within_any(&canon, &self.read_roots) {
            return Err(format!(
                "拒绝读取：{} 不在允许读取的目录内",
                user_path(&canon)
            ));
        }
        Ok(canon)
    }

    /// 校验可写文件路径：父目录必须在写根内；已存在的文件还要查真实目标（防符号链接逃逸）。
    pub fn write_file(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("输出路径为空".to_string());
        }
        let path = Path::new(raw);
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent =
            std::fs::canonicalize(parent).map_err(|e| format!("输出目录不可用 {parent:?}：{e}"))?;
        if !within_any(&parent, &self.write_roots) {
            return Err(format!(
                "拒绝写入：{} 不在允许写入的目录内",
                user_path(&parent)
            ));
        }
        let name = path.file_name().ok_or_else(|| format!("不是文件路径：{raw}"))?;
        let target = parent.join(name);
        if target.exists() {
            let canon =
                std::fs::canonicalize(&target).map_err(|e| format!("无法访问 {target:?}：{e}"))?;
            if !within_any(&canon, &self.write_roots) {
                return Err(format!("拒绝写入：{} 指向允许目录之外", user_path(&target)));
            }
            if canon.is_dir() {
                return Err(format!("目标是目录：{}", user_path(&canon)));
            }
            if !self.overwrite {
                return Err(format!(
                    "文件已存在（加 --overwrite 或 overwrite=true 才覆盖）：{}",
                    user_path(&canon)
                ));
            }
            return Ok(canon);
        }
        Ok(target)
    }

    /// 校验可写目录：必要时在写根内创建。
    pub fn write_dir(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("输出目录为空".to_string());
        }
        let path = Path::new(raw);
        if path.exists() {
            let canon =
                std::fs::canonicalize(path).map_err(|e| format!("输出目录不可用 {raw}：{e}"))?;
            if !within_any(&canon, &self.write_roots) {
                return Err(format!(
                    "拒绝写入：{} 不在允许写入的目录内",
                    user_path(&canon)
                ));
            }
            if !canon.is_dir() {
                return Err(format!("不是目录：{}", user_path(&canon)));
            }
            return Ok(canon);
        }
        // 不存在的目录：检查最近的已存在祖先，再创建。
        let mut ancestor = path.to_path_buf();
        while !ancestor.exists() {
            if !ancestor.pop() {
                return Err(format!("无法解析输出目录：{raw}"));
            }
        }
        let canon = std::fs::canonicalize(&ancestor)
            .map_err(|e| format!("输出目录不可用 {ancestor:?}：{e}"))?;
        if !within_any(&canon, &self.write_roots) {
            return Err(format!(
                "拒绝写入：{} 不在允许写入的目录内",
                user_path(&canon)
            ));
        }
        std::fs::create_dir_all(path).map_err(|e| format!("创建输出目录失败 {raw}：{e}"))?;
        let canon = std::fs::canonicalize(path).map_err(|e| format!("输出目录不可用 {raw}：{e}"))?;
        if !within_any(&canon, &self.write_roots) {
            return Err(format!("拒绝写入：{} 不在允许写入的目录内", user_path(&canon)));
        }
        Ok(canon)
    }
}

fn within_any(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// 批量产物目录：不允许覆盖时要求目录为空（引擎会直接覆盖同名文件）。
fn ensure_dir_usable(policy: &FilePolicy, dir: &Path) -> Result<(), String> {
    if policy.overwrite() {
        return Ok(());
    }
    let non_empty = std::fs::read_dir(dir)
        .map_err(|e| format!("读取输出目录失败 {dir:?}：{e}"))?
        .next()
        .is_some();
    if non_empty {
        return Err(format!(
            "输出目录非空（加 --overwrite 或 overwrite=true 才允许覆盖）：{}",
            user_path(dir)
        ));
    }
    Ok(())
}

/// 把 Windows 规范化路径前缀（`\\?\`）还原成用户熟悉的形式。
fn user_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    s.into_owned()
}

// ---------------------------------------------------------------- 结果类型

/// 预览/导出的单页 PNG。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageImage {
    pub path: String,
    pub width: u32,
    pub height: u32,
}

/// `render_preview` 结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderOutput {
    pub pages: Vec<PageImage>,
    /// 无法识别的公式（不阻断渲染）
    pub warnings: Vec<models::MathDiagnostic>,
}

/// PNG 批量导出结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutput {
    pub files: Vec<String>,
}

/// PDF 导出结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfOutput {
    pub path: String,
}

/// 区域自动撑高测量结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionMeasure {
    pub index: usize,
    pub needed_h: f32,
}

/// 文档底图导入结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentOutput {
    pub pages: Vec<String>,
    pub regions: Vec<UiRegion>,
    /// docx 里的 Word 公式数（PDF 输入为 0）
    pub omml_count: usize,
}

// ---------------------------------------------------------------- 能力说明

/// 接口能力说明（MCP `capabilities` 工具 / CLI `capabilities` 子命令共用）。
pub fn capabilities() -> serde_json::Value {
    serde_json::json!({
        "name": "handwrite-sim-agent",
        "version": env!("CARGO_PKG_VERSION"),
        "protocols": ["mcp-stdio", "cli"],
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "operations": [
            "validate_params",
            "render_preview",
            "export_png",
            "export_pdf",
            "measure_regions",
            "import_docx",
            "import_markdown",
            "import_document",
            "list_fonts",
            "detect_grid",
        ],
        "notes": [
            "所有文件读写都受 --allow-read / --allow-write 根目录限制",
            "默认不覆盖已有文件（需显式 overwrite）",
            "import_document 处理 PDF/docx 底图时需要 pdfium 动态库；docx 还需要 Word 或 LibreOffice",
            "参数对象与桌面端 UiParams 完全同构（camelCase JSON）"
        ]
    })
}

// ---------------------------------------------------------------- 操作

/// 参数对象里所有会被引擎打开的文件路径，都必须落在读根内
/// （字体、背景、多页底图、角色字体、区域字体、run 字体）。
fn check_params_files(policy: &FilePolicy, p: &UiParams) -> Result<(), String> {
    fn check(policy: &FilePolicy, path: &str) -> Result<(), String> {
        if path.trim().is_empty() {
            return Ok(());
        }
        policy.read_path(path).map(|_| ())
    }
    check(policy, &p.font_path)?;
    check(policy, &p.background_path)?;
    if p.sdt_enabled {
        check(policy, &p.sdt_pack_path)?;
    }
    for page in &p.background_pages {
        check(policy, page)?;
    }
    for role in &p.roles {
        check(policy, &role.font_path)?;
    }
    for region in &p.regions {
        check(policy, &region.font_path)?;
        for para in &region.paragraphs {
            for run in &para.runs {
                if let Some(font) = &run.style.font_path {
                    check(policy, font)?;
                }
            }
        }
    }
    for para in &p.paragraphs {
        for run in &para.runs {
            if let Some(font) = &run.style.font_path {
                check(policy, font)?;
            }
        }
    }
    Ok(())
}

/// 解析并校验参数 JSON（camelCase，与桌面端同构）。
pub fn validate_params(params: &UiParams) -> Result<models::HandwritingParams, String> {
    checked_params(params)
}

/// 识别背景稿纸的格子（GUI / CLI 的「一键对齐格子」）：
/// 返回格宽、行步进、格子原点与格数，可直接填进 `UiParams.grid`。
/// 背景里没有方格时返回 `None`（不是错误）。
pub fn detect_grid(
    policy: &FilePolicy,
    background_path: &str,
) -> Result<Option<handwrite_sim::core::grid::GridDetection>, String> {
    let path = policy.read_path(background_path)?;
    engine::detect_grid_from_background(&path.to_string_lossy()).map_err(|e| e.to_string())
}

/// 渲染预览页到 `out_dir`，返回每页 PNG 路径与尺寸。
pub fn render_preview(
    policy: &FilePolicy,
    params: &UiParams,
    out_dir: &str,
    seed: u64,
) -> Result<RenderOutput, String> {
    check_params_files(policy, params)?;
    let hp = checked_params(params)?;
    let dir = policy.write_dir(out_dir)?;
    let (mut pages, diag) =
        engine::render_all_pages_preview_with_diag(&hp, seed).map_err(|e| e.to_string())?;
    if params.bounds_visible {
        let color = models::parse_color(params.bounds_color.trim()).unwrap_or([76, 166, 166]);
        for page in pages.iter_mut() {
            *page = engine::overlay_bounds(page, &hp, color);
        }
    }

    let mut out = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let path = dir.join(format!("preview-{seed}-{i}.png"));
        if path.exists() && !policy.overwrite() {
            return Err(format!(
                "文件已存在（加 --overwrite 或 overwrite=true 才覆盖）：{}",
                user_path(&path)
            ));
        }
        page.save(&path).map_err(|e| format!("保存预览图失败 {path:?}：{e}"))?;
        out.push(PageImage {
            path: user_path(&path),
            width: page.width(),
            height: page.height(),
        });
    }
    Ok(RenderOutput {
        pages: out,
        warnings: diag.math,
    })
}

/// 全分辨率导出 PNG（`0.png`、`1.png`…）到 `out_dir`。
pub fn export_png(
    policy: &FilePolicy,
    params: &UiParams,
    out_dir: &str,
    seed: u64,
) -> Result<ExportOutput, String> {
    check_params_files(policy, params)?;
    let hp = checked_params(params)?;
    let dir = policy.write_dir(out_dir)?;
    // engine::export 会直接覆盖同名文件：不允许覆盖时要求目录为空。
    ensure_dir_usable(policy, &dir)?;
    let files = engine::export(&hp, &dir, seed).map_err(|e| e.to_string())?;
    Ok(ExportOutput {
        files: files.iter().map(|f| user_path(f)).collect(),
    })
}

/// 导出位图层 PDF 到 `out_path`。
pub fn export_pdf(
    policy: &FilePolicy,
    params: &UiParams,
    out_path: &str,
    seed: u64,
) -> Result<PdfOutput, String> {
    check_params_files(policy, params)?;
    let hp = checked_params(params)?;
    let path = policy.write_file(out_path)?;
    engine::export_pdf(&hp, &path, seed).map_err(|e| e.to_string())?;
    Ok(PdfOutput {
        path: user_path(&path),
    })
}

/// 每个含公式区域"内容实际需要的高度"。
pub fn measure_regions(policy: &FilePolicy, params: &UiParams, seed: u64) -> Result<Vec<RegionMeasure>, String> {
    check_params_files(policy, params)?;
    let hp = checked_params(params)?;
    let list = engine::DefaultEngine::new(seed)
        .measure_region_heights(&hp)
        .map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .map(|(index, needed_h)| RegionMeasure { index, needed_h })
        .collect())
}

/// 导入 docx 正文（文字路径），返回段落与公式报告。
pub fn import_docx(
    policy: &FilePolicy,
    path: &str,
    font_size: f32,
) -> Result<DocxImportOutput, String> {
    let path = policy.read_path(path)?;
    let (paras, report) = docx_io::load_paragraphs_with_report(&path, font_size)?;
    let doc_font_family = docx_io::detect_doc_font_family(&paras);
    Ok(DocxImportOutput {
        paragraphs: paras
            .iter()
            .map(|p| params::UiParagraph::from_paragraph_with_font_size(p, font_size))
            .collect(),
        doc_font_family,
        math_report: report,
    })
}

/// 导入 Markdown 正文：转成与桌面端同构的段落（标题字号 / 首行缩进 / 表格 /
/// 公式 / 图片占位等），返回段落与未能支持语法的提示。
pub fn import_markdown(
    policy: &FilePolicy,
    path: &str,
    font_size: f32,
) -> Result<MarkdownImportOutput, String> {
    let font_size = if font_size.is_finite() && font_size > 0.0 {
        font_size.max(1.0)
    } else {
        36.0
    };
    let path = policy.read_path(path)?;
    let imported = markdown_io::load_paragraphs(&path, font_size)?;
    Ok(MarkdownImportOutput {
        paragraphs: imported
            .paragraphs
            .iter()
            .map(|p| params::UiParagraph::from_paragraph_with_font_size(p, font_size))
            .collect(),
        warnings: imported.warnings,
    })
}

/// 导入文档底图（PDF/docx）到 `out_dir`，返回页面与区域。
pub fn import_document(
    policy: &FilePolicy,
    path: &str,
    out_dir: &str,
    extract_regions: bool,
) -> Result<DocumentOutput, String> {
    let path = policy.read_path(path)?;
    let dir = policy.write_dir(out_dir)?;
    // 底图导入会清理/覆盖同前缀的旧页图：不允许覆盖时要求目录为空。
    ensure_dir_usable(policy, &dir)?;
    let omml_count = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("docx"))
    {
        docx_io::count_omml_formulas(&path).unwrap_or(0)
    } else {
        0
    };
    let (pages, regions) = doc_render::document_to_page_images_opt(&path, &dir, 200, extract_regions)
        .map_err(|e| e.to_string())?;
    Ok(DocumentOutput {
        pages: pages.iter().map(|p| user_path(p)).collect(),
        regions: regions.iter().map(UiRegion::from).collect(),
        omml_count,
    })
}

/// 系统字体列表（与桌面端字体选择器同源）。
pub fn list_fonts() -> Vec<SystemFontItem> {
    system_fonts::list_system_fonts()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_policy(dir: &Path, overwrite: bool) -> FilePolicy {
        FilePolicy::new(vec![dir.to_path_buf()], vec![dir.to_path_buf()], overwrite).unwrap()
    }

    #[test]
    fn read_path_allows_inside_and_rejects_outside() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("a.txt");
        std::fs::write(&inside, b"x").unwrap();
        let policy = temp_policy(dir.path(), false);
        assert!(policy.read_path(inside.to_str().unwrap()).is_ok());

        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("b.txt");
        std::fs::write(&outside, b"x").unwrap();
        let err = policy.read_path(outside.to_str().unwrap()).unwrap_err();
        assert!(err.contains("拒绝读取"), "{err}");
    }

    #[test]
    fn write_file_requires_overwrite_for_existing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.txt");
        std::fs::write(&target, b"old").unwrap();
        let policy = temp_policy(dir.path(), false);
        assert!(policy.write_file(target.to_str().unwrap()).is_err());

        let policy = temp_policy(dir.path(), true);
        assert_eq!(
            policy.write_file(target.to_str().unwrap()).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );
    }

    #[test]
    fn write_dir_creates_under_root_and_rejects_outside() {
        let dir = tempfile::tempdir().unwrap();
        let policy = temp_policy(dir.path(), false);
        let nested = dir.path().join("a/b/c");
        let created = policy.write_dir(nested.to_str().unwrap()).unwrap();
        assert!(created.is_dir());

        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("x");
        let err = policy.write_dir(outside.to_str().unwrap()).unwrap_err();
        assert!(err.contains("拒绝写入"), "{err}");
    }

    #[test]
    fn params_file_paths_are_policy_checked() {
        let dir = tempfile::tempdir().unwrap();
        let policy = temp_policy(dir.path(), false);
        let outside = tempfile::tempdir().unwrap();
        let font = outside.path().join("f.ttf");
        std::fs::write(&font, b"x").unwrap();
        let p = UiParams {
            font_path: font.to_string_lossy().into_owned(),
            ..UiParams::default()
        };
        let err = check_params_files(&policy, &p).unwrap_err();
        assert!(err.contains("拒绝读取"), "{err}");

        let inside = dir.path().join("f.ttf");
        std::fs::write(&inside, b"x").unwrap();
        let p = UiParams {
            font_path: inside.to_string_lossy().into_owned(),
            ..UiParams::default()
        };
        check_params_files(&policy, &p).unwrap();
    }

    #[test]
    fn batch_output_dir_must_be_empty_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let policy = temp_policy(dir.path(), false);
        ensure_dir_usable(&policy, dir.path()).unwrap();
        std::fs::write(dir.path().join("x.png"), b"x").unwrap();
        assert!(ensure_dir_usable(&policy, dir.path()).is_err());
        let policy = temp_policy(dir.path(), true);
        ensure_dir_usable(&policy, dir.path()).unwrap();
    }

    #[test]
    fn capabilities_lists_operations() {
        let cap = capabilities();
        let ops = cap["operations"].as_array().unwrap();
        assert!(ops.iter().any(|v| v == "render_preview"));
        assert!(ops.iter().any(|v| v == "import_markdown"));
        assert_eq!(cap["protocols"][0], "mcp-stdio");
    }

    #[test]
    fn import_markdown_returns_ui_paragraphs_and_respects_policy() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.md");
        std::fs::write(&file, "# 标题\n\n正文 $x^2$\n\n- 项\n").unwrap();
        let policy = temp_policy(dir.path(), false);
        let out = import_markdown(&policy, &file.to_string_lossy(), 36.0).unwrap();
        assert_eq!(out.paragraphs.len(), 3, "标题 + 正文 + 列表项");
        assert_eq!(out.paragraphs[0].runs[0].style.font_size, Some(57.6));
        assert_eq!(out.paragraphs[1].indent_em, 2.0);
        assert!(out.paragraphs[1].text.contains("\\(x^2\\)"));
        assert_eq!(out.paragraphs[2].text, "· 项");
        assert!(out.warnings.is_empty());

        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("x.md");
        std::fs::write(&outside_file, "x").unwrap();
        let err = import_markdown(&policy, &outside_file.to_string_lossy(), 36.0).unwrap_err();
        assert!(err.contains("拒绝读取"), "{err}");
    }

    #[test]
    fn params_json_is_the_desktop_shape() {
        // 桌面端 UiParams 是 camelCase；缺省字段走 default。
        let p: UiParams = serde_json::from_str(r#"{"fontSize":36,"lineSpacing":48}"#).unwrap();
        assert_eq!(p.font_size, 36.0);
        assert_eq!(p.line_spacing, 48.0);
    }
}
