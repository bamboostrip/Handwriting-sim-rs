# Word 公式（OMML）识别导入 —— 设计与实施方案

> 关联：issue #10 的后续能力；承接《2026-12-04-latex-formula-design.md》§2.6 与 D5（"Word 公式编辑器 OMML 不识别"）
> 日期：2026-12-07　｜　状态：**已评审修订**（评审意见已并入 §4.4 / §5 / §6）
> 目标读者：实施开发者。本文定义用户可见行为、转换规则、模块接口、测试与工期。

## 0. 摘要

**做什么**：docx 文本导入时，把 Word / WPS 公式编辑器写出的 **OMML** 转成 LaTeX（行内 `$…$` / 独立 `$$…$$`），
直接进入现有公式管线（手写渲染、折行、诊断、PNG/PDF 同源），用户不用手抄。

**不做什么**：公式 OCR、MathType / OLE / 图片公式、PDF 里的公式、PPT、公式编号还原。

**为什么值得做**：现状不是"不支持"，而是"**转坏**"——实测 `\frac{-b}{2a}` 导入后变成 `求-b2a的值`
（分子分母拍平成两个 run，分数线消失）。本文的方案（对话里的 B 方案）是把这个已知错误修掉，
且不引依赖、不联网、不增体积。

**工作量**：4.5 ~ 5.5 人日（M1 转换器 + M2 接入 + M3 前端提示 + M4 真实样本打磨）。

## 1. 背景与现状

### 1.1 现在 docx 里的公式会发生什么

`crates/core/src/core/docx_io.rs` 的 `parse_body_stream` 用 quick-xml 流式解析，按 **local name** 匹配标签。
OMML 的 `<m:t>` 与 `<w:t>` local name 都是 `t`，于是公式文本被当成普通文字收进 run：

```text
<w:t>求</w:t> + <m:f><m:num>-b</m:num><m:den>2a</m:den></m:f> + <w:t>的值</w:t>
        ↓ 现有解析结果
run "求" → run "-b" → run "2a" → run "的值"     段落文字 = "求-b2a的值"
```

结论：**字符抓到了，结构丢了**。渲染出来是一串乱序手写字符，比不识别更糟（用户以为程序坏了）。

### 1.2 两条导入路径（必须先分清）

| | 导入 docx（文字） | 导入文档底图（PDF/Word） |
|---|---|---|
| 命令 | `import_docx` → `docx_io::load_paragraphs` | `import_document` → `doc_render`（LibreOffice 转 PDF 后栅格化） |
| 公式位置 | 段落文本 runs | 底图像素 |
| OMML 公式 | 当前拍平成乱码 | 印刷体保留在底图上（正确显示，但不是手写） |
| 图片/OLE 公式 | 直接丢失（没有文字） | 印刷体保留在底图上 |

本文的改造只影响**文字导入**；底图导入保持既有行为，只增加一句提示。

**关键约束**：两条路径共用 `parse_body_stream`（底图路径经 `load_body_stream` 取表格视图，
单元格文本要拿去和 PDF 字形流匹配）。因此公式转换必须做成**可选模式**：
文字导入 `convert_math = true`，底图路径 `convert_math = false`（保持改造前行为）。

## 2. 用户可见行为

### 2.1 文字导入：能转的直接转

- 行内公式 `<m:oMath>` → `$…$`，跟正文同段落；
- 独立公式 `<m:oMathPara><m:oMath>` → `$$…$$`（Word 里独立公式本来就单独占段）；
- 结果就是普通文本，用户可以继续编辑、加粗、换角色——和手打 `$…$` 完全等价。

### 2.2 转不了的：占位 + 报告，不静默丢

- 结构里出现未支持的节点：**尽力递归**取子内容；如果最终仍无法生成**可被公式管线接受**的 LaTeX，
  插入占位符 `[公式]`（ASCII 方括号 + 常用汉字，任何手写字体都能画，且不撞 `{{…}}` / `【…】` 标签语法）；
- 一条公式内多处未知结构只记 1 条问题（避免刷屏），结构名去重，最多保留 5 条；
- 导入完成后，在右栏顶部出现一条**可关闭**的提示（沿用 `presetNotice` 的 `hint-line setup-note` 样式）：

  > 已识别 12 处 Word 公式；10 处已转为手写公式；其中 1 处无法转换，已用 [公式] 占位；2 处结构不完整，已尽力转换，请检查。
  > 另有 2 个 OLE / 图片公式对象无法识别，已跳过。未识别结构：m:limLow。　[关闭]

- 提示本身列出未识别结构名（如 `m:limLow`），不做单独的「详情」展开，也附带"图片公式建议改用底图导入"的说明。
  不承诺"第 N 段"定位：空段/表格会让原始段落序号与导入后的段落序号对不上，收益不值这个复杂度。
- 若公式识别开关（`math_enabled`）当前是关闭的，提示里追加一句"公式识别已关闭，导入的 `$…$` 会按普通文字显示"。

### 2.3 图片 / MathType / 扫描件：识别不了就算了

- `w:object`（OLE，MathType 的老形态）计数并提示，**不尝试猜测**；
- 单独的 `v:imagedata`（VML 图片，普通图片也用它）**不计数**，避免把普通图片误报成公式；
  它若位于 `w:object` 内，已随外层对象计一次，不重复计；
- 普通图片（`w:drawing`）不计数、不提示；
- 提示文案明确给出两条出路：改用「导入文档底图」保留原样，或在区域里用「ƒ 公式」重敲。

### 2.4 底图导入：提示"想要手写请用文字导入"

- `import_document` 在处理 docx 前先扫一遍 document.xml 统计 OMML 数量（`docx_io::count_omml_formulas`，
  只数 `m:oMath`，不数外层 `m:oMathPara`，避免一个公式算两次）；
- 若 `> 0`，导入完成后提示："文档含 8 处 Word 公式，当前按原样印刷保留；若要整卷手写，请改用「导入 docx」。"
- 不改变底图内容（公式仍是印刷体）。PDF 输入不扫描，计数为 0。

### 2.5 边界

- 公式编号（`#(1)`）、Word 的"公式数组"对齐点（`m:eqArr` 内 `&`）不还原，按普通多行处理；
- WPS 私有扩展不做专门适配；WPS 保存的 docx 一般仍是标准 OMML；
- `{{…}}` 高亮标签与 `$…$` 同时存在时互不干扰。转换器保证自己的输出里不出现相邻双花括号
  （`{{` 统一改写为 `{ {`，数学模式里空格无语义），因此 OMML 不会踩标签语法；
  用户手写的 `\frac{{a}}{{b}}` 仍沿用 LaTeX 规格 §2.6 的已知限制。
- 转换后的 LaTeX 必须是**单行、首尾无空白**：`$…$` 的首尾不能是空白、不能跨行
  （math_scan §2.1 规则），否则整条公式不会被识别。`m:t` 里的换行统一折成空格。

### 2.6 导入方式怎么选（写进帮助文档与导入提示）

| 你手里是什么 | 推荐入口 | 结果 |
|---|---|---|
| Word/WPS 源文件，公式是自己用公式编辑器敲的 | **导入 docx（文字）** | 公式转 LaTeX → 手写 ✓ |
| Word 源文件，但公式是题库复制的图片/MathType | 导入文档底图 | 公式按印刷体保留；答案区仍可手写 |
| 只有 PDF / 扫描件 | 导入文档底图 | 整页当底图，公式保持印刷体 |
| 公式只想手写几条 | 任一方式导入后，在区域里用「ƒ 公式」 | 手动输入 LaTeX |

导入提示条里给一行"下一步"建议（不做一键切换，避免把用户当前编辑内容顶掉；要做的话见 D5）。

## 3. 数据流与落点

```
docx(zip) → word/document.xml
   │
   ├─ w:p / w:r / w:t            → 现有文字 / 对齐 / 缩进 / 高亮   （不变）
   └─ m:oMath / m:oMathPara      → 读取子树 → omml::convert → "$…$" 文本 run
   │
   ▼
Vec<Paragraph> + DocxMathReport → 引擎公式扫描 → 排版 → 绘制（全部复用现有管线）
```

| 文件 | 改动 |
|---|---|
| `crates/core/src/core/omml.rs` | **新增**：OMML 子树 → LaTeX 的递归转换器 + 自检 + 单测 |
| `crates/core/src/core/docx_io.rs` | `parse_body_stream` 增加 `convert_math` 模式与 `DocxMathReport`；拦截 `m:oMath*`；统计 OLE；`load_paragraphs_with_report`；`count_omml_formulas` |
| `crates/core/src/core/mod.rs` | `pub mod omml;` |
| `src-tauri/src/params.rs` | `DocxImportOutput` 增加 `math_report`；`DocumentImportResult` 增加 `omml_count` |
| `src-tauri/src/main.rs` | `import_docx` 透传报告；`import_document` 增加 OMML 计数 |
| `src/types.ts` / `src/api.ts` / `src/store.ts` | 报告类型 + `importNotice` 状态 + 文案 |
| `src/components/ParamsPanel.vue` | 顶部可关闭的导入提示（`import-note`） |
| `CHANGELOG.md` / `README.md` / `HelpModal.vue` | 行为说明与"Word 公式怎么导入" |

## 4. 模块接口

### 4.1 `omml.rs`

```rust
/// 一条公式的转换结果。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct OmmlConverted {
    /// 不含定界符的 LaTeX 源码；placeholder 时为空。
    pub latex: String,
    /// 未能完全转换（latex 是尽力结果）。
    pub degraded: bool,
    /// 无法生成可用的 LaTeX，调用方应插入占位符。
    pub placeholder: bool,
    /// 未识别结构名（去重，最多 5 条，用于诊断）。
    pub unknown: Vec<String>,
}

/// `inner_xml` 是 `<m:oMath>` 或 `<m:oMathPara>` 的内部 XML（含子元素标记）。
pub fn convert(inner_xml: &str, display: bool) -> OmmlConverted;
```

实现：

- `Reader::from_str` + 先构轻量节点树（local name、属性、文本、子节点），再递归下降；
  所有 `m:*Pr` / `m:argPr` / `m:ctrlPr` 只读属性、不产出内容（但结构元素要从里面读 `chr/pos/begChr/degHide/limLoc/…`）；
- **配额**：单条公式节点数上限 4096、嵌套深度上限 128；超限直接 `placeholder`（防炸栈）。
  输出 LaTeX 上限 1800 字节（公式管线 `MAX_SRC_BYTES = 2000`，留余量）；超限 `placeholder`。
- **收尾自检**（顺序固定）：
  1. 把 `\r` `\n` `\t` 折成空格；
  2. `trim()`；
  3. 相邻双花括号 `{{` 改写为 `{ {`（数学模式空格无语义；否则会被 docx 的 `{{…}}` 标签语法吃掉）；
  4. 若为空 → 返回空结果（不占位：Word 里也不可见，调用方跳过）；
  5. 用 `ratex_parser::parse` 试解析（core 已依赖，成本低）；失败 → `placeholder = true`、`latex.clear()`。
- 任何输入不得 panic（单测包含随机截断 XML）。

### 4.2 `docx_io.rs`

```rust
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DocxMathReport {
    /// 识别到的 OMML 公式数（oMath / oMathPara 顶层各算 1）
    pub equations: usize,
    /// 成功转换且无未知结构
    pub converted: usize,
    /// 有未知结构但给出了尽力结果
    pub degraded: usize,
    /// 无法转换、已插入 [公式] 占位
    pub placeholder: usize,
    /// OLE 对象数（w:object）
    pub ole_objects: usize,
    /// 未识别结构样本（去重，最多 5 条）
    pub unknown: Vec<String>,
}

/// 现有入口保持不变（内部丢弃报告）。
pub fn load_paragraphs(path: &Path, font_size: f32) -> Result<Vec<Paragraph>, String>;

/// 新增：带报告的文字导入。
pub fn load_paragraphs_with_report(
    path: &Path,
    font_size: f32,
) -> Result<(Vec<Paragraph>, DocxMathReport), String>;

/// 底图导入用：只统计公式数量，不改写文本。
pub fn count_omml_formulas(path: &Path) -> Result<usize, String>;
```

`parse_body_stream(xml, registry, report, convert_math)`：
`load_paragraphs*` 传 `convert_math = true`；`load_body_stream`（底图路径）传 `false`。
测试 helper `parse_body_stream_for_test` 保持旧签名（`convert_math = false` + 临时报告），
另加 `parse_body_stream_math_for_test` 给公式集成测试用。

### 4.3 插入顺序

拦截发生在 `parse_body_stream` 的 `Event::Start`，位于 `txbx_depth > 0` 的 `continue` 之后：

```rust
b"oMath" | b"oMathPara" if convert_math
    && (in_body_para || in_cell_para)
    && cell_inner_tbl == 0 => {
    // 1) 先把"公式前面的文字"落成 run，保证顺序
    flush_pending_run(...);
    // 2) 读出子树（slice reader：read_text 返回开始/结束标签之间的原始内部 XML，
    //    含嵌套标记，且会吃掉对应结束标签；主循环不会再看到它们）
    let inner = reader.read_text(e.name()).map_err(|err| format!("解析公式 XML 失败：{err}"))?;
    let display = name == b"oMathPara";
    let conv = omml::convert(inner.as_ref(), display);
    // 3) 计数
    report.equations += 1;
    for name in &conv.unknown { report.note_unknown(name); }
    if conv.placeholder {
        report.placeholder += 1;
        cur_run_text.push_str(PLACEHOLDER);
    } else {
        if conv.degraded { report.degraded += 1 } else { report.converted += 1 }
        cur_run_text.push_str(if display { "$$" } else { "$" });
        cur_run_text.push_str(&conv.latex);
        cur_run_text.push_str(if display { "$$" } else { "$" });
    }
    continue;
}
```

要点：

- **命名空间**：`oMath` / `oMathPara` 这两个 local name 只属于数学命名空间，直接按 local name 判定即可，
  不再依赖 `m:` 前缀（不同生成器可能换前缀）；`m:t` 之类仍走原有的 local-name 逻辑。
- `read_text` 会吃掉对应的结束标签（含嵌套同名），主循环不会再看到它们；`in_t` / `in_run` 等状态不受影响。
  读失败时整份导入报错（与现有 malformed XML 的处理一致），不做半吞。
- 只在**正文段落**（`in_body_para` 且 `tbl_depth == 0`）拦截。文字导入会丢掉整个表格
  （`load_paragraphs` 只收 Paragraph 元素），表格里的公式转了也没人看，还会让提示条计数
  与用户实际看到的内容对不上；底图路径本来就不转换。
- **样式**：`flush_pending_run` **不会**重置 `cur_run_props`（只清文本，且会把段落字体写回 props）。
  公式 run 因此沿用当前 run 上下文；实际文档里 `m:oMath` 是 `w:r` 的兄弟，`</w:r>` 已重置过 props。
  不为公式单独造样式。
- OLE 统计：只在 `w:object` 的 Start/End 上计数，`v:imagedata` 不单独计（见 §2.3）。

## 5. OMML → LaTeX 映射

### 5.1 结构件

| OMML | LaTeX | 备注 / 默认值 |
|---|---|---|
| `m:f` | `\frac{num}{den}` | `m:num` / `m:den`；`m:type` 忽略 |
| `m:sSup` | `{base}^{sup}` | |
| `m:sSub` | `{base}_{sub}` | |
| `m:sSubSup` | `{base}_{sub}^{sup}` | |
| `m:sPre` | `{}_{sub}^{sup}{base}` | 少见 |
| `m:rad` | `\sqrt{e}` / `\sqrt[deg]{e}` | `m:degHide val=1` 或空 `m:deg` 时不带可选参数 |
| `m:nary` | `\sum_{sub}^{sup} e` 等 | `m:chr` 决定算子，见 §5.4；`chr` **默认 `∫`**；`subHide/supHide` 为 1 时省略；`limLoc=undOvr` 加 `\limits` |
| `m:d` | `\left beg … \right end` | `m:begChr`/`m:endChr`/`m:sepChr`，**默认 `(` `)` `|`**；空定界符 → `.`；多个 `m:e` 用 `m:sepChr` 明文连接（不用 `\middle`：`,` 之类不是合法定界符） |
| `m:m` | `\begin{matrix} a & b \\ c & d \end{matrix}` | `m:mr` 行、`m:e` 列 |
| `m:eqArr` | `\begin{aligned} … \\ … \end{aligned}` | 对齐点不还原 |
| `m:acc` | `\hat{}` `\bar{}` `\vec{}` `\dot{}` `\ddot{}` `\tilde{}` `\check{}` `\acute{}` `\grave{}` `\breve{}` | 按 `m:chr` 组合字符映射，**默认 U+0302 → `\hat`** |
| `m:bar` | `\overline{}` / `\underline{}` | `m:pos`（top/bot），**默认 bot** |
| `m:groupChr` | `\overbrace{}` / `\underbrace{}` | `m:chr` + `m:pos`；常与 `m:limLow/limUpp` 嵌套 |
| `m:limLow` / `m:limUpp` | `\underset{lim}{base}` / `\overset{lim}{base}` | 见 §5.5 的算子名特判 |
| `m:func` | `\sin …` / `\operatorname{…}` | `m:fName` 命中常用函数表时用命令，否则 `\operatorname` |
| `m:box` | `{}`（透明盒） | 只保留内容 |
| `m:borderBox` | `\boxed{}` | |
| `m:phant` | `\phantom{}` | |
| `m:r` | 文本 + 样式 | 见 §5.3 |
| `m:ctrlPr` / `m:*Pr` / `m:argPr` | 不产出内容 | 结构元素仍从对应 `*Pr` 读属性 |

### 5.2 文本与符号

- `m:r/m:t` 文本：空格转 `~`（数学模式会吞空格），`\r\n\t` 折成空格；
  符号命令后紧跟字母时补一个空格（否则 `αx` 会拼成未知命令 `\alphax`，定界符同理）；
- LaTeX 特殊字符转义：`\`→`\backslash `、`{`→`\{`、`}`→`\}`、`$`→`\$`、`&`→`\&`、`#`→`\#`、
  `%`→`\%`、`_`→`\_`、`^`→`\hat{}`、`~`→`\tilde{}`、`[`→`{[}`、`]`→`{]}`；
- Unicode 数学符号映射（常用集）：`α…ω`→`\alpha…\omega`、`∑`→`\sum`、`∫`→`\int`、`≤`→`\le`、`≥`→`\ge`、
  `≠`→`\ne`、`≈`→`\approx`、`×`→`\times`、`÷`→`\div`、`±`→`\pm`、`∞`→`\infty`、`→`→`\to`、
  `⇒`→`\Rightarrow`、`∈`→`\in`、`⊂`→`\subset`、`∪`→`\cup`、`∩`→`\cap`、`°`→`^\circ`、`′`→`'`；
- 未映射字符原样输出（RaTeX 对多数 Unicode 数学字符有符号表，能画就画，不能画由 T3 兜底）；
- 中文文本（如 `已知`）留在数学模式：RaTeX 有 CJK 回落，手写字体负责画（见 LaTeX 规格 §2.2）。加样本测试。

### 5.3 `m:r` 的样式

读 `m:rPr`：

- `m:sty val`：`p`→`\mathrm{}`、`b`→`\mathbf{}`、`i`→`\mathit{}`、`bi`→`\boldsymbol{}`
  （缺省不包；`\boldsymbol` 不支持时退 `\mathbf{\mathit{…}}`，实现时先验证）；
- `m:nor`（普通文字）→ `\mathrm{}`；
- `m:scr val`：`double-struck`→`\mathbb{}`、`script`→`\mathcal{}`、`fraktur`→`\mathfrak{}`、
  `sans-serif`→`\mathsf{}`、`monospace`→`\mathtt{}`。

### 5.4 nary 算符表

`∑ \sum`、`∏ \prod`、`∫ \int`、`∬ \iint`、`∭ \iiint`、`∮ \oint`、`⋃ \bigcup`、`⋂ \bigcap`、
`⋁ \bigvee`、`⋀ \bigwedge`；其余字符原样输出。

### 5.5 算子名

`lim max min sin cos tan cot sec csc log ln exp arcsin arccos arctan sinh cosh tanh det gcd sup inf Pr arg dim ker hom deg`：
`m:limLow`/`m:limUpp` 的底数是这些名字时输出 `\lim_{…}`（而不是 `\underset{…}{lim}`，后者是斜体字母且语义更差）；
`m:func` 的 `m:fName` 同理。Word 常把 `lim` 写成 `limLow` 而不是 `m:func`，这条特判是主力路径。

### 5.6 兜底

- 未知元素：递归其子节点，按文档顺序拼接（内容尽量不丢），并记入 `unknown`、`degraded = true`；
- 属性元素（`*Pr`、`argPr`、`ctrlPr`）不算未知，不触发 degraded；
- 递归后仍为空 → 空结果（不占位）；自检失败（超长 / 无法解析）→ `placeholder = true`，调用方插入 `[公式]`；
- 任何输入不得 panic（`omml` 单测包含随机截断 XML）。

## 6. 测试与验收

### 6.1 单元测试（`omml.rs`，用 XML 片段，不依赖 docx）

- 20+ 构造各一条：分式（含嵌套）、上下标、`sSubSup`、根式（有/无次数）、`nary`（含 `limLoc` / 默认 `∫`）、
  自定义定界符、2×2 矩阵、`eqArr` 两行、`acc` 各重音、`bar` 上下与默认、`func`（sin / 自定义）、
  `limLow`（`lim` 与普通底数）、`groupChr`、`borderBox`、`m:r` 各样式、Unicode 符号、空格与转义字符、中文文本；
- 未知节点 → `degraded` 且内容保留；
- 超长/超深/截断 XML → 不 panic 且 `placeholder`；
- 空公式（只有属性节点）→ 空结果、不占位（Word 里本来也不可见，调用方跳过）；
- **输出卫生**：任何用例的 `latex` 都不含 `{{`、换行、首尾空白，且 `ratex_parser::parse` 成功；
- **管线往返**：对每个用例，把 `latex` 包成 `$…$` 后交给 `math_scan::scan` 必须切出公式，
  再交给 `math_render::plan` 必须成功（这是"能真正画出来"的验收，字符串相等不算数）。

### 6.2 集成测试（`docx_io.rs`）

- `文字 + 行内公式 + 文字` → runs 顺序为 `["文字", "$…$", "文字"]`；
- 独立公式段落 → 段落文字为 `$$…$$`；
- 表格里的公式 → 不转换、不计数（文字导入丢表格；底图路径保持旧文本）；
- 无公式 docx → 输出与改造前**逐字节一致**（回归红线）；
- **含公式 docx 的底图路径**：`load_body_stream`（`convert_math = false`）的表格视图文本与改造前一致；
- OLE 统计：`w:object` ×2 → `ole_objects == 2`；单独 `v:imagedata` 不计数；
- `count_omml_formulas` 对无公式 / 行内 / 独立 / 表格内公式计数正确。

### 6.3 端到端

- 合成 docx（复用测试里的 `zip_docx`，根元素补 `xmlns:m`）→ `load_paragraphs` → 断言含 `$`；
- 导入含公式 docx → 预览出现手写公式，无诊断；
- 含未知结构的 docx → 预览出现 `[公式]`，顶部提示条计数正确；
- 底图导入含公式 docx → 底图公式保持印刷体，提示条建议改用文字导入。

## 7. 工期

| # | 任务 | 估计 |
|---|---|---|
| M1 | `omml.rs` 转换器 + 自检 + 单测（含管线往返） | 2~2.5 天 |
| M2 | `docx_io` 拦截/模式拆分 + 报告 + 回归 | 1 天 |
| M3 | Tauri 命令 + 前端提示条 + 帮助文档 | 0.5 天 |
| M4 | 真实样本（Word/WPS 各 3~5 份）打磨 | 1~1.5 天 |
| | **合计** | **4.5~5.5 天** |

## 8. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 未知 OMML 结构导致转换结果语义错误 | 中 | 递归兜底 + `degraded` 报告 + 用户可编辑 LaTeX；样本回归 |
| 真实文档多为 MathType/OLE 图片公式 | 高 | 统计并提示"无法识别，建议底图导入"；不承诺覆盖 |
| 转换后公式与原文混排位置错乱 | 中 | 拦截前 `flush_pending_run`，有顺序测试 |
| 生成的 LaTeX 被标签语法 / `$` 扫描规则吃掉 | 高 | `{{`→`{ {`、单行、trim、`ratex_parser` 自检、管线往返测试 |
| 大文档性能 | 低 | 只解析 `oMath` 子树；节点/深度/长度上限 |
| 无公式 docx 输出变化 | 高 | 只在 `m:oMath*` 分支生效 + 逐字节回归测试 |
| 底图路径表格匹配被改写影响 | 中 | `convert_math = false` 保持旧行为 + 回归测试 |
| WPS 变体 | 中 | 首批样本覆盖 Word 与 WPS；异常结构降级 |

## 9. 待确认项（都已给默认值）

| # | 事项 | 默认 |
|---|---|---|
| D1 | 未能转换的占位符形态 | `[公式]`（ASCII 方括号 + 常用汉字，不与 `{{…}}` / `【…】` 冲突，任何字体都能画） |
| D2 | 导入前是否询问"转换 / 不转换" | 不询问，直接转换 + 事后提示（原文本来就是乱码，没有保留价值） |
| D3 | 独立公式是否强制单独成段 | 跟随 Word 原结构（`m:oMathPara` 通常已在独立段） |
| D4 | MathType/OLE 是否计入"公式数" | 单独计 `ole_objects`，不混入 `equations` |
| D5 | 提示条是否提供「改用底图导入」一键切换 | 暂不做，只给文案；后续可让 store 记住上次导入路径再切换 |
| D6 | 报告是否带段落定位 | 不带（原始段落序号与导入后序号对不上，改为列结构名） |
