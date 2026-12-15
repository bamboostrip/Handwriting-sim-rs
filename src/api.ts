//! Tauri IPC 封装：命令调用 + 原生文件对话框。
//!
//! 命令名/参数与 src-tauri/src/main.rs 一一对应（v2 自动做 camelCase ↔ snake_case）。

import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open, save } from "@tauri-apps/plugin-dialog";
import type {
  DocxImportOutput,
  DocumentImportResult,
  DownloadProgressPayload,
  FormulaPreviewArgs,
  GridDetection,
  MarkdownImportOutput,
  PresetItem,
  PngPage,
  RegionMeasure,
  RenderPreviewOutput,
  SystemFontItem,
  UiParams,
  UpdateInfo,
} from "./types";

/** 本地文件 → asset 协议 URL（需 tauri.conf.json assetProtocol scope 覆盖） */
export const assetUrl = (path: string): string => convertFileSrc(path);

export const api = {
  renderPreview: (params: UiParams) =>
    invoke<RenderPreviewOutput>("render_preview", { params }),
  /** 公式对话框实时预览：单条 LaTeX → 白底 PNG */
  renderFormulaPreview: (args: FormulaPreviewArgs) =>
    invoke<PngPage>("render_formula_preview", { args }),
  /** 每个含公式区域"内容实际需要的高度" */
  measureRegions: (params: UiParams) =>
    invoke<RegionMeasure[]>("measure_regions", { params }),
  exportFiles: (params: UiParams, dir: string) =>
    invoke<string[]>("export_files", { params, dir }),
  exportPdf: (params: UiParams, path: string) =>
    invoke<void>("export_pdf", { params, path }),
  /** 返回 DocxImportOutput（段落文本、对齐、首行缩进 em、富文本 Runs 与检测到的文档字体） */
  importDocx: (path: string, fontSize: number) =>
    invoke<DocxImportOutput>("import_docx", { path, fontSize }),
  /** 导入 Markdown：返回与 UiParams 同构的段落与未支持语法提示 */
  importMarkdown: (path: string, fontSize: number) =>
    invoke<MarkdownImportOutput>("import_markdown", { path, fontSize }),
  importDocument: (path: string, extractRegions?: boolean) =>
    invoke<DocumentImportResult>("import_document", { path, extractRegions }),
  listPresets: () => invoke<PresetItem[]>("list_presets"),
  loadPreset: (path: string) => invoke<UiParams>("load_preset", { path }),
  savePreset: (params: UiParams, path: string) =>
    invoke<void>("save_preset", { params, path }),
  defaultPresetDir: () => invoke<string>("default_preset_dir"),
  pathExists: (path: string) => invoke<boolean>("path_exists", { path }),
  /** 只读图片文件头，返回 [宽, 高]；失败为 null（框选坐标换算用） */
  imageDimensions: (path: string) =>
    invoke<[number, number] | null>("image_dimensions", { path }),
  /** 检查更新：查询 GitHub Releases 最新版本 */
  checkForUpdates: (currentVersion: string) =>
    invoke<UpdateInfo>("check_for_updates", { currentVersion }),
  /** 分块下载更新包到本地临时目录 */
  downloadUpdate: (url: string, fileName?: string) =>
    invoke<string>("download_update", { url, fileName }),
  /** 启动 Windows 便携版覆盖重启脚本 */
  applyPortableUpdate: (newFilePath: string) =>
    invoke<void>("apply_portable_update", { newFilePath }),
  /** 调用系统默认浏览器打开 URL */
  openUrl: (url: string) => invoke<void>("open_url", { url }),
  /** 监听下载进度推送 */
  onDownloadProgress: (cb: (payload: DownloadProgressPayload) => void) =>
    listen<DownloadProgressPayload>("update-download-progress", (e) => cb(e.payload)),
  /** 获取系统当前原生深浅色主题 */
  getSystemTheme: () => invoke<string>("get_system_theme"),
  /** 监听操作系统主题切换事件 */
  onSystemThemeChanged: (cb: (theme: string) => void) =>
    listen<string>("system-theme-changed", (e) => cb(e.payload)),
  /** 获取系统已安装字体列表 */
  listSystemFonts: () => invoke<SystemFontItem[]>("list_system_fonts"),
  /** 识别背景稿纸的格子；null = 背景里没有方格 */
  detectGrid: (backgroundPath: string) =>
    invoke<GridDetection | null>("detect_grid", { backgroundPath }),
};




const filters = {
  font: [{ name: "字体文件", extensions: ["ttf", "ttc", "otf"] }],
  image: [{ name: "图片", extensions: ["png", "jpg", "jpeg", "webp", "bmp"] }],
  docx: [{ name: "Word 文档", extensions: ["docx"] }],
  markdown: [{ name: "Markdown", extensions: ["md", "markdown", "txt"] }],
  document: [{ name: "文档", extensions: ["pdf", "docx"] }],
  preset: [{ name: "预设", extensions: ["json"] }],
  pdf: [{ name: "PDF", extensions: ["pdf"] }],
  sdtPack: [{ name: "SDT 轨迹包", extensions: ["zip"] }],
};

export const dialogs = {
  pickFont: () => open({ filters: filters.font, multiple: false }),
  pickImage: () => open({ filters: filters.image, multiple: false }),
  pickDocx: () => open({ filters: filters.docx, multiple: false }),
  pickMarkdown: () => open({ filters: filters.markdown, multiple: false }),
  pickDocument: () => open({ filters: filters.document, multiple: false }),
  pickPreset: () => open({ filters: filters.preset, multiple: false }),
  pickSdtPack: () => open({ filters: filters.sdtPack, multiple: false }),
  savePresetAs: (defaultDir: string) =>
    save({
      title: "保存预设",
      filters: filters.preset,
      defaultPath: joinPath(defaultDir, "preset.json"),
    }),
  pickFolder: (title?: string) => open({ directory: true, multiple: false, title }),
  savePdf: () =>
    save({ title: "导出 PDF", filters: filters.pdf, defaultPath: "handwrite.pdf" }),
};

function joinPath(dir: string, name: string): string {
  return dir.replace(/[\\/]+$/, "") + "\\" + name;
}
