//! 前端 ↔ 后端共享类型：与 src-tauri/src/params.rs 的 UiParams 镜像（camelCase）。

export interface UiTextRunStyle {
  roleId?: number;
  highlight?: string | null;
  fontPath?: string | null;
  fontFamily?: string | null;
  fontSize?: number | null;
  fill?: string | null;
  printed?: boolean;
  /** 不参与 $…$ / \(…\) 公式扫描（代码/行内代码） */
  noMath?: boolean;
}

export interface UiTextRun {
  text: string;
  style?: UiTextRunStyle;
}

/** Word 公式（OMML）导入报告（对应 crate 的 DocxMathReport）。 */
export interface DocxMathReport {
  /** 识别到的 OMML 公式数 */
  equations: number;
  /** 成功转换且无未知结构 */
  converted: number;
  /** 有未知结构但给出了尽力结果 */
  degraded: number;
  /** 无法转换、已插入 [公式] 占位 */
  placeholder: number;
  /** OLE 对象数（MathType 等） */
  oleObjects: number;
  /** 未识别结构样本（最多 5 条） */
  unknown: string[];
}

export interface DocxImportOutput {
  paragraphs: UiParagraph[];
  docFontFamily?: string | null;
  mathReport?: DocxMathReport;
}

/** Markdown 导入结果（对应 crate 的 MarkdownImportOutput）。 */
export interface MarkdownImportOutput {
  paragraphs: UiParagraph[];
  /** 未支持语法的提示（例如 `<newpage>` 暂不支持强制分页） */
  warnings?: string[];
}

export interface DocumentImportResult {
  pages: string[];
  regions: UiRegion[];
  /** docx 底图导入时统计到的 OMML 公式数 */
  ommlCount?: number;
}

export interface UiParagraph {
  text: string;
  /** 0 左对齐 / 1 居中 / 2 右对齐 */
  align: number;
  /** 首行缩进（字符数 em） */
  indentEm: number;
  runs?: UiTextRun[];
}

export interface UiHandwritingRole {
  id: number;
  name: string;
  highlight?: string | null;
  fontPath: string;
  printed: boolean;
  fontSize?: number | null;
  fill?: string | null;
  wordSpacing?: number | null;
  lineSpacing?: number | null;
  fontSizeSigma?: number | null;
  wordSpacingSigma?: number | null;
  lineSpacingSigma?: number | null;
  perturbXSigma?: number | null;
  perturbYSigma?: number | null;
  perturbThetaSigma?: number | null;
  miswriteRate?: number | null;
  miswriteStrikeoutStyleIndex?: number | null;
}

/** 框选文字区域（背景原始像素坐标） */
export interface UiRegion {
  x: number;
  y: number;
  w: number;
  h: number;
  text: string;
  /** 绑定的角色 ID（0 为默认角色） */
  roleId?: number;
  /** 绑定的高亮颜色名称（如 "yellow", "cyan", "pink", null = 无高亮） */
  highlight?: string | null;
  fontPath: string;
  printed: boolean;
  fontSize: number;
  page: number;
  /** 所属表格序号（1 基；null = 非表格区域） */
  tableIndex?: number | null;
  /** 对齐方式：0 左 / 1 居中 / 2 右（应用于区域整体文本） */
  align: number;
  /** 首行缩进（字符数 em；0 = 无） */
  indentEm: number;
  /** 区域内各段落排版信息（各段独立设置对齐与缩进） */
  paragraphs?: UiParagraph[];

  // ---- 逐区域覆盖项（null = 跟随主设置）----
  wordSpacing?: number | null;
  lineSpacing?: number | null;
  fontSizeSigma?: number | null;
  wordSpacingSigma?: number | null;
  lineSpacingSigma?: number | null;
  perturbXSigma?: number | null;
  perturbYSigma?: number | null;
  perturbThetaSigma?: number | null;
  /** 错字率 0~1 */
  miswriteRate?: number | null;
  /** 涂改方式索引；null = 跟随主设置 */
  miswriteStrikeoutStyleIndex?: number | null;
  /** 文字颜色 #RRGGBB；null = 跟随主设置 */
  fill?: string | null;
  /** 区域边距（像素；null / 0 = 紧贴框边界，默认 0） */
  marginTop?: number | null;
  marginBottom?: number | null;
  marginLeft?: number | null;
  marginRight?: number | null;
}

/** 图形标注类型 id（与 src-tauri/src/params.rs、core shapes.rs 的 as_id 逐字一致） */
export type UiShapeKind =
  | "line" | "arrow" | "polyline" | "rect" | "ellipse" | "triangle"
  | "brace_left" | "brace_right" | "bracket_left" | "bracket_right"
  | "check" | "underline";

export interface UiShape {
  kind: UiShapeKind;
  /** 1 基页码 */
  page: number;
  /** 背景原始像素包围盒（允许负宽高，后端归一化） */
  x: number; y: number; w: number; h: number;
  /** 显式顶点（line/arrow 必须给 2 点，用于保留方向），背景原始像素 */
  points?: [number, number][];
  /** 线宽（原始像素） */
  thickness: number;
  /** 手绘抖动幅度（原始像素，0 = 直尺） */
  jitter: number;
  /** 实心（rect/ellipse/triangle 生效） */
  filled: boolean;
  /** "#RRGGBB"；null/缺省 = 跟随主墨色 */
  fill?: string | null;
  /** 每图形随机种子 */
  seed: number;
}

/** 墨迹级后处理参数（与 core models::InkEffects 镜像；数值 0~1） */
export interface UiInkEffects {
  enabled: boolean;
  /** 弹性形变强度（1 = 参考实现的 0.003em 位移） */
  elasticity: number;
  /** 墨色浓淡缓慢变化幅度 */
  densityJitter: number;
  /** 飞白触发概率 */
  dryBrushProbability: number;
  /** 飞白处最低不透明度 */
  dryBrushMinOpacity: number;
}

export interface UiParams {
  fontPath: string;
  backgroundPath: string;
  backgroundPages: string[];
  fontSize: number;
  wordSpacing: number;
  lineSpacing: number;
  wordSpacingSigma: number;
  lineSpacingSigma: number;
  fontSizeSigma: number;
  perturbXSigma: number;
  perturbYSigma: number;
  perturbThetaSigma: number;
  marginTop: number;
  marginBottom: number;
  marginLeft: number;
  marginRight: number;
  fill: string;
  miswriteRate: number;
  miswriteModeIndex: number;
  miswriteStrikeoutStyleIndex: number;
  text: string;
  paragraphs: UiParagraph[];
  regions: UiRegion[];
  /** 图形标注（背景原始像素坐标，与 regions 同一坐标系） */
  shapes: UiShape[];
  roles?: UiHandwritingRole[];
  endChars: string;
  startChars: string;
  boundsVisible: boolean;
  boundsColor: string;
  /** 稿纸格子对齐；null/缺省 = 按字距行距自由排版 */
  grid?: GridLayout | null;
  /** 是否把 `$…$` / `$$…$$` 识别为公式（缺省 = 开启） */
  mathEnabled?: boolean;
  /** 是否启用 SDT 轨迹渲染（实验性） */
  sdtEnabled?: boolean;
  /** 自定义 SDT 轨迹包路径（zip 或目录）；留空 = 使用内置 sdt_trajectories.zip */
  sdtPackPath?: string;
  /** 墨迹级后处理（弹性 / 浓淡 / 飞白） */
  ink?: UiInkEffects;
}

/** 稿纸格子布局（背景原始像素坐标）：第 (行, 列) 格左上角为 (x0 + 列*cellW, y0 + 行*rowStep) */
export interface GridLayout {
  x0: number;
  y0: number;
  /** 格宽 = 横向步进 */
  cellW: number;
  /** 行步进（含行间空隙） */
  rowStep: number;
  /** 格子高（纵向居中用；0 = 同 rowStep） */
  cellH: number;
  /** 每行格数 */
  cols: number;
  /** 每页行数 */
  rows: number;
  /** 字是否在格内居中 */
  center: boolean;
}

/** 背景格子识别结果（detect_grid 命令） */
export interface GridDetection {
  grid: GridLayout;
  verticalLines: number;
  horizontalLines: number;
  /** 置信度 0~1 */
  confidence: number;
  imageSize: [number, number];
}

/** 一处无法识别的公式（render_preview 的 warnings） */
export interface MathDiagnostic {
  /** null/缺省 = 正文；数字 = 第 N 个文字区域 */
  region?: number | null;
  /** 段落下标 */
  para: number;
  /** 公式在段落文本中的字节偏移 */
  col: number;
  /** 公式源码（截断到 80 字符） */
  src: string;
  /** 中文原因 */
  message: string;
}

/** render_preview 返回：预览页 + 公式诊断 */
export interface RenderPreviewOutput {
  pages: PngPage[];
  warnings: MathDiagnostic[];
}

/** 公式对话框实时预览的入参 */
export interface FormulaPreviewArgs {
  /** LaTeX 源码（不含定界符） */
  src: string;
  /** true = 独立公式（Display 样式） */
  display: boolean;
  fontPath: string;
  fontSize: number;
  /** 墨水色 #RRGGBB */
  fill: string;
}

/** 区域自动撑高：内容实际需要的高度（区域坐标系 px） */
export interface RegionMeasure {
  index: number;
  neededH: number;
}

/** render_preview 返回的单页预览 PNG */
export interface PngPage {
  path: string;
  width: number;
  height: number;
}

export interface PresetItem {
  name: string;
  path: string;
}

export interface UpdateInfo {
  version: string;
  tagName: string;
  title: string;
  body: string;
  htmlUrl: string;
  assetName: string;
  assetUrl: string;
  assetSize: number;
  hasUpdate: boolean;
}

export interface DownloadProgressPayload {
  received: number;
  total: number;
  percent: number;
}

export interface SystemFontItem {
  name: string;
  family: string;
  path: string;
}
