# 许可策略

## 现状

- **应用代码**：MIT（`LICENSE`，`crates/core/Cargo.toml` 声明 `license = "MIT"`）
- **桌面壳**：Tauri 2（MIT / Apache-2.0）
- **前端**：Vue 3 + Naive UI（MIT）
- **历史**：早期 Slint 版本（GPLv3）已随 `feat/tauri2` 分支移除，本文件此前关于
  Slint / GPLv3 的描述已过期，现按实际依赖重写。

## 公式相关依赖（2026-12 新增）

| crate / 资源 | 许可 | 备注 |
|---|---|---|
| `ratex-types` / `ratex-font` / `ratex-lexer` / `ratex-parser` / `ratex-layout` | MIT | 纯 Rust 的 KaTeX 兼容排版引擎（0.1.16 锁定） |
| `ratex-katex-fonts` | MIT（代码）+ **SIL OFL 1.1**（字体） | 20 个 KaTeX 数学字体，编译进二进制 |

KaTeX 字体只作为公式里"手写字体缺字"的兜底（`∂ ⋯ ∘ ℝ` 这类罕见符号），
不用于正文；OFL 1.1 允许随软件分发与内嵌，要求保留版权与许可声明——
声明抄在 `packaging/fonts-README.txt`（四个打包点都会拷贝这个文件）。

**README 的承诺同步更新**：发布包仍然"不包含任何**手写**字体文件"；
内置的数学字体属于 OFL 资源的例外，已在 README「字体与版权」一节写明。

## 其他依赖许可

| crate | 许可 | 备注 |
|-------|------|------|
| ab_glyph | MIT/Apache-2.0 | 字体光栅化 |
| image | MIT/Apache-2.0 | 图像 IO |
| rand / rand_distr | MIT/Apache-2.0 | 随机数 |
| serde / serde_json | MIT/Apache-2.0 | 序列化 |
| thiserror | MIT/Apache-2.0 | 错误类型 |
| zip / quick-xml | MIT/Apache-2.0 | docx 解析 |
| printpdf / lopdf | MIT | PDF 导出 |
| fast_image_resize | MIT/Apache-2.0 | 预览降采样 |
| pdfium-render | MIT/Apache-2.0 | PDF 底图（运行时依赖 pdfium 动态库） |
| tempfile | MIT/Apache-2.0 | 测试 |

全部宽松许可，无商业约束。

## 合规检查

- [x] 发布包不含手写字体文件（版权隔离，与 Python 版一致）
- [x] 内置 KaTeX 字体随包附带 OFL 1.1 声明（`fonts/README.txt`）
