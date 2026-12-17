# Agent 接入（MCP / CLI）

本文说明如何让 AI Agent 或脚本在**无 GUI**的情况下调用手写模拟器的生成、导出与文档导入能力。

- 协议：**MCP（stdio）** 优先，另有等价的 **CLI**。
- 平台：Windows / macOS / Linux（文档底图导入依赖 pdfium；docx 转 PDF 还依赖 Word 或 LibreOffice，见 §7）。
- 权限：所有读写都限制在启动时显式授权的根目录内，默认不覆盖已有文件。

## 1. 架构

```
crates/core   纯 Rust 渲染引擎（无 GUI）
crates/api    共享接口层：UiParams、系统字体、文件权限、Agent 操作
crates/cli    handwrite-sim-cli（命令行）
crates/mcp    handwrite-sim-mcp（MCP stdio 服务）
src-tauri     桌面应用（Tauri）——新增接口不影响它
```

CLI 与 MCP 都只是 `handwrite_sim_api::agent` 的薄包装，**不复制任何笔迹/排版逻辑**。

## 2. 启动

发布包的便携 zip 里带三个程序，**拿到 exe 就能用，不需要源码**：

| 程序 | 用途 |
|---|---|
| `handwrite-sim.exe` | 桌面界面 |
| `handwrite-sim-cli.exe` | 命令行 / 脚本入口 |
| `handwrite-sim-mcp.exe` | MCP stdio 服务（由 Agent 客户端启动） |

在终端里直接运行（PowerShell 记得 `.\`）：

```powershell
.\handwrite-sim-cli.exe capabilities
.\handwrite-sim-cli.exe list-fonts
```

单文件 exe 升级包只包含桌面程序；要用 CLI / MCP 请下载便携 zip。
MCP 客户端配置示例见 [`examples/agent/mcp-config.example.json`](../examples/agent/mcp-config.example.json)：

```json
{
  "mcpServers": {
    "handwrite-sim": {
      "command": "D:\\path\\to\\handwrite-sim-mcp.exe",
      "args": ["--allow-read", "D:\\docs", "--allow-write", "D:\\agent-out"]
    }
  }
}
```

从源码开发时用等价的 cargo 命令：

```powershell
cargo run -p handwrite-sim-cli -- capabilities
cargo run -p handwrite-sim-mcp -- --allow-read D:\docs --allow-write D:\agent-out
```

服务实现的 MCP 方法：`initialize`、`ping`、`tools/list`、`tools/call`；消息为每行一条 JSON-RPC 2.0。

## 3. 权限模型

- `--allow-read <目录>` / `--allow-write <目录>` 可重复；两个都不给时默认当前工作目录。
- 只给 `--allow-read` 时**不**允许写入；反之亦然。最小权限，不隐式放大。
- 参数对象里的文件路径同样检查：`fontPath`、`backgroundPath`、`backgroundPages`、`roles[].fontPath`、
  `regions[].fontPath`、`paragraphs[].runs[].style.fontPath`、开启 SDT 时的自定义 `sdtPackPath`
  都必须落在读根内（`sdtPackPath` 留空使用内置轨迹包，不占用文件权限）。
- 路径先规范化（`canonicalize`）：`..`、符号链接都按真实目标判断，逃不出根目录。
- 已存在的输出文件默认拒绝覆盖，需启动时加 `--overwrite`。
- 输出目录不存在时会在写根内自动创建；输出**文件**的父目录必须已存在。
- 批量产物（`export_png`、`import_document`）在未加 `--overwrite` 时要求输出目录为空
  （引擎会直接覆盖/清理同名页图）。
- 权限检查与真正写入之间存在极小的 TOCTOU 窗口；面向本地可信 Agent，不做文件句柄级锁定。
- `--params` 指向的参数文件本身是配置输入，按命令行给的路径直接读取；
  参数对象里引用的字体、背景等资源才受读根限制。

## 4. 工具 / 命令

| MCP 工具 | CLI 子命令 | 输入 | 输出 |
|---|---|---|---|
| `capabilities` | `capabilities` | — | 版本、平台、操作列表 |
| `validate_params` | `validate --params p.json` | `params` | 规范化后的 UiParams |
| `render_preview` | `render --params p.json --out DIR` | `params`, `outDir`, `seed?` | 每页 PNG 路径/尺寸 + 公式诊断 |
| `export_png` | `export-png --params p.json --out DIR` | `params`, `outDir`, `seed?` | `0.png`… 文件列表 |
| `export_pdf` | `export-pdf --params p.json --out FILE.pdf` | `params`, `outPath`, `seed?` | PDF 路径 |
| `measure_regions` | `measure --params p.json` | `params`, `seed?` | 含公式区域所需高度 |
| `import_docx` | `import-docx --input FILE.docx [--out-params p.json]` | `inputPath`, `fontSize?` | 段落 + Word 公式报告 |
| `import_markdown` | `import-markdown --input FILE.md [--out-params p.json]` | `inputPath`, `fontSize?` | UiParams 同构段落 + `warnings`（未支持语法） |
| `import_document` | `import-document --input FILE --out DIR` | `inputPath`, `outDir`, `extractRegions?` | 页面、区域、OMML 计数 |
| `list_fonts` | `list-fonts` | — | 系统字体列表 |
| `detect_grid` | `detect-grid --background FILE` | `backgroundPath` | 稿纸格子（格宽 / 行步进 / 原点 / 格数）；无方格返回 `null` |

CLI 额外支持 `--font` / `--background` 覆盖参数里的字体与背景路径；`--params -` 从标准输入读参数。

`detect_grid` 的结果可以直接写进 `params.grid`（`{ x0, y0, cellW, rowStep, cellH, cols, rows, center }`），
开启后正文按「一字一格」排版：纯文本与段落正文（含导入 docx / Markdown）都生效；段落每段
另起一行，格位优先所以段落对齐与首行缩进不参与，格子模式下 `$…$` 按普通字符占格。

`import_markdown` 把 Markdown 转成与桌面端编辑器同构的段落（标题按级别放大字号、正文首行缩进
2 字符、引用、有序/无序/任务列表、代码块、表格、行内/块级公式、图片占位、`<br>`/`<p>`/`<noindent>`/`<img>`）。
粗体/斜体/删除线只保留文字；表格按等宽文本近似排版；`<newpage>` 暂不支持强制分页，会在 `warnings` 中提示。
配合 `--font` 与 `--background` 时，`--out-params` 写出的参数文件可直接交给 `render` / `export-pdf`
（否则需自行补全 `fontPath` / `backgroundPath`），并参与现有公式与手写排版链路。

## 5. 参数格式

`params` 与桌面端 `UiParams` 完全同构（camelCase JSON），见 [`examples/agent/params.example.json`](../examples/agent/params.example.json)：

```json
{
  "fontPath": "C:/Windows/Fonts/simkai.ttf",
  "backgroundPath": "backgrounds/A4纯白.webp",
  "text": "行内公式 $\\frac{a}{b}$ 与文字混排。",
  "fontSize": 36,
  "lineSpacing": 48
}
```

缺省字段回落到 UiParams 默认值。`fontPath` 与背景是必需的（引擎校验会给出中文错误）。
可选实验字段：`sdtEnabled` + `sdtPackPath`（SDT 轨迹包；`sdtPackPath` 留空 = 内置
`sdt_trajectories.zip`，自定义包支持 zip 或 `.npy` 目录；包内为 `4e00.npy` 这类
float32 `(N,5)` 轨迹，未覆盖字符回退字体）；`ink`（手写层墨迹后处理
`{ enabled, elasticity, densityJitter, dryBrushProbability, dryBrushMinOpacity }`，0~1）。

## 6. 端到端示例

[`examples/agent/run-example.ps1`](../examples/agent/run-example.ps1) 覆盖「导入 Word → 合并参数 → 渲染 → 导出 PDF」：

```powershell
.\examples\agent\run-example.ps1 `
  -Font C:\Windows\Fonts\simkai.ttf `
  -Docx D:\docs\作业.docx `
  -Out D:\agent-out
```

手动等价步骤：

```powershell
# 1) 导入 Word 正文，并写出一份可用的参数文件
cargo run -p handwrite-sim-cli -- import-docx --input D:\docs\作业.docx `
  --font C:\Windows\Fonts\simkai.ttf --background backgrounds\A4纯白.webp `
  --out-params D:\agent-out\params.json `
  --allow-read D:\docs --allow-write D:\agent-out

# 2) 渲染预览与 PDF（参数里引用的字体/背景目录要加入读根）
cargo run -p handwrite-sim-cli -- render --params D:\agent-out\params.json --out D:\agent-out\preview `
  --allow-read C:\Windows\Fonts --allow-read backgrounds --allow-write D:\agent-out
cargo run -p handwrite-sim-cli -- export-pdf --params D:\agent-out\params.json --out D:\agent-out\out.pdf `
  --allow-read C:\Windows\Fonts --allow-read backgrounds --allow-write D:\agent-out
```

## 7. 平台与限制

- **无状态**：每次调用带完整参数；没有跨调用的会话状态。
- **导入文档底图**：PDF 栅格化需要运行时的 `pdfium` 动态库（exe 旁或系统 PATH）；
  docx 转 PDF 需要本机 Word（Windows）或 LibreOffice。缺少时返回明确错误，服务本身照常运行。
- **超时**：MCP 服务每次工具调用默认 120 秒超时（`--timeout-secs` 调整）；超时返回错误结果，不阻塞后续请求。
  超时只放弃等待，已经开始的渲染线程不会被强制终止（本地进程，由客户端自行退出）。
- **输出尺寸**：预览是按页面尺寸的 PNG，A4 300 DPI 时单页可达 4096×5783，注意磁盘与传输体积。
- **字体**：Agent 必须给出字体文件的绝对路径，并把它所在目录加入 `--allow-read`。

## 8. 测试

```powershell
cargo nextest run -p handwrite-sim-api -p handwrite-sim-cli -p handwrite-sim-mcp
```

此外 `cargo nextest run --workspace` 覆盖桌面端回归。
