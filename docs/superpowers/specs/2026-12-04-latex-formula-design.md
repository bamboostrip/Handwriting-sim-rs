# LaTeX 公式手写渲染 —— 设计与实施方案

> 关联：[issue #10【功能建议】支持复杂 LaTeX 数学公式的手写渲染](https://github.com/bamboostrip/Handwriting-sim-rs/issues/10)
> 日期：2026-12-04　｜　状态：**已评审通过（二次评审，含 9 项修订 R1~R9），可按本文开工**；开工前只需 §9 的 D1 签字
> 读者：实施开发者。本文定义用户可见行为、模块接口、关键算法、任务拆解与验收标准。
> 依据：选型与观感已在仓库外做过一次性试验验证（§3、附录 A / B）。试验脚本约 1100 行、不入库，做 T4 / T5 时可向项目负责人索取作参考。

> **修订记录（2026-12-04 二次评审）**
>
> 二次评审把技术底座逐条复算了一遍：RaTeX 0.1.16 拉进临时 crate 实跑，§3 的事实表、附录 A 的 DisplayList 形态、附录 C.3 的三组尺寸全部复现（误差 0）。
> 评审结论是"能解决问题"，但补了 9 处**会返工**的东西，已直接并入本文，实施时按本文执行、不必回看原稿：
>
> | 编号 | 修订点 | 落点 |
> |---|---|---|
> | R1 | **T1 字形墨宽 ≠ RaTeX 预留 advance**，必须居中放置 + 超宽缩字号 + 放宽等价替换（原稿完全没提，直接决定"与正文协调"这条验收） | §2.2、§5.4.1、附录 D |
> | R2 | `FormulaPlan` 缺 `stretchy_delim`，§2.2 的括号一致性规则**无法实现** | §5.4 |
> | R3 | 新旧切带/分页**必须两条路径共存**；纯文本转段落会改变全文随机流、丢 `TextAreaTooSmall` 语义 | §5.6、§5.7 |
> | R4 | `shapes::shape_coverage` 已 `pub`，`stroke_coverage` 只做薄封装，不另写一套包围盒/夹取 | §5.5 |
> | R5 | KaTeX 字体的 upem 归一化是 T3 能画对的前提，必须加回归单测锁死 | §3、§5.2 |
> | R6 | 公式识别默认常开会改变**存量文档**语义，加 `math_enabled` 开关 | §2.1、§5.7、§9 D7 |
> | R7 | 工期由 10~11 天上调到 **15±3 人日**，并加"M1 前置预检"门 | §0、§6、§8 |
> | R8 | README"不含任何字体文件"是明确承诺，内嵌 OFL 字体需负责人签字；`docs/03-licensing.md` 已过期 | §5.10、§9 D1 |
> | R9 | 附录 A 缺"样式"维度（Text/Display 用的字号档不同），照抄会写挂单测；补实测 advance 表 | 附录 A、附录 D |

## 0. 摘要

**目标**：用户在任何能输入文字的地方（正文、段落、文字区域、Word 导入的段落）写 `$…$` 或 `$$…$$`，预览与导出（PNG / PDF）里就得到手写风格的公式；写错的公式原样显示源码并给出中文提示，不影响其余内容。

**核心做法（三件事）**

1. **排版交给 RaTeX**（MIT、纯 Rust 的 KaTeX 兼容排版引擎）：输入 LaTeX，输出"每个符号画在哪儿"的清单（`DisplayList`）。
2. **符号按三层来源显示**——这是"编进 exe 的不是手写字体"这个问题的答案：
   - **手写字体**（用户自己选的那款）画字母、数字、汉字，以及它本来就有的符号；
   - **括号、根号、分数线、∑ ∫、箭头、帽子这些"结构件"不用任何字体**，直接用图形标注现成的手绘笔刷（`shapes::Pen`）画出来；
   - 内置的 KaTeX 字体**只做最后的兜底**，只在"手写字体缺字、又不属于结构件"的罕见符号上出现（如 `∂`、`⋯`、`∘`、`ℝ`）。
3. **公式作为一个不可拆的"行内盒子"接进现有排版**，字形和笔画都写进现有的分层布尔掩码——现有的逐笔画扰动、颜色、打印体、区域裁剪、预览 / PNG / PDF 一致性全部自动继承，不需要新的合成通道。

**本期不做**：markdown 导入、识别 Word 公式编辑器里的公式（OMML）、化学式 `\ce{}`、Python 版同步。

**兼容性**：数据模型只新增一个开关字段 `math_enabled`（默认 `true`，旧 JSON 不写该字段时按 `true` 处理），公式本身就是文本里的 `$…$`，旧预设 JSON 全部可读；**`math_enabled = false` 或不含公式的文字走原代码路径，输出逐字节不变**。

**工作量**：约 14~16 人日，按 **15 ± 3 人日** 安排（原估 10~11 天，二次评审上调：T4 手绘结构件观感与 T7 排版接入是两个真大头；R1 的横向适配也算在 T4/T5 里）；分 3 个里程碑，M1 结束先交样张确认观感再继续，**并在 T4 正式开工前先加一道 0.5 天的"M1 前置预检"**（见 §6）——手绘结构件这条路走不通要在第 3 天知道，而不是第 8 天。

## 1. 背景

issue #10 要的是"LaTeX → 手写笔迹"：分式 / 上下标 / 根式 / 矩阵 / 积分求和，能和正文混排，PNG 与 PDF 一致，无效 LaTeX 报错。issue 全文没有提 markdown。

| issue 的要求 | 本方案对应 | 章节 |
|---|---|---|
| 复杂公式（分式、上下标、根式、矩阵、积分求和…） | RaTeX 排版，覆盖 KaTeX 常用子集 | §3、§5.4 |
| 手写观感 | 三层符号来源 + 现有笔画扰动 | §2.2、§5.5 |
| 与正文混排 | 行内 `$…$`，不可拆盒子 + 行高自适应 | §2.1、§5.6 |
| PNG / PDF 一致 | PDF 导出本来就是 300 DPI 位图；公式进了掩码就天然一致 | §5.6 |
| 无效 LaTeX 报错 | 原样显示源码 + 中文提示，不拖垮整篇 | §2.5 |
| 额外决定：公式太宽 | 按需折行 **和** 自动缩小，两个都做 | §2.3 |

## 2. 用户可见行为

### 2.1 语法

| 写法 | 含义 | 排版样式 |
|---|---|---|
| `$…$` | 行内公式 | Text：紧凑，分式用小号 |
| `$$…$$` | 独立公式 | Display：分式全尺寸，∑ ∫ 的上下限在正上 / 正下方 |

规则（对齐 pandoc，避免把日常的美元金额误判成公式）：

- 开始 `$` 后面、结束 `$` 前面不能是空白（`$ x $` 不算公式，按普通文字显示）；
- 结束 `$` 后面不能紧跟数字（`我有 $5 和 $6` 不算公式）；
- `$…$` 内不能有换行；`$$…$$` 必须在同一段落内闭合（跨段落的 `$$` 不支持）；
- `\$` 输出普通的 `$`；落单的 `$` 当普通字符；
- `\(…\)`、`\[…\]` 自动当作对应的两种写法处理（RaTeX 自己不认这两种定界符）；
- 公式必须完整地位于**同一个文字 run** 内（富文本里给半个公式换颜色会把公式切成两个 run，此时 `$` 按普通字符处理）；
- 公式用所在 run 的字体、字号、颜色，多角色混排照常生效；公式整体随该处字号缩放（1 em = 该处字号）；
- 独立公式不自动居中，用段落对齐控制。
- **开关**：`HandwritingParams.math_enabled`（默认 `true`）。关掉后 `$` 一律按普通字符处理，整段走原代码路径。加这个开关的理由：公式识别默认常开，会让**存量文档**里原本当普通字符的 `$…$`（如"成本$a$元"）突然变成公式；上面三条 pandoc 规则只挡得住金额场景（`$5`、`$ x $`），挡不住别的。

### 2.2 符号从哪来（三层）

| 层 | 用于 | 来源 | 例子 |
|---|---|---|---|
| T1 手写字体 | 普通字符 | 该文字 run 解析出的字体（角色字体 / 区域字体 / 主字体） | `a x y 0 1 2 + = < > ≤ → α β π 中 文` |
| T2 手绘笔画 | 结构件 | 图形标注的手绘笔刷 `shapes::Pen`，**不用字体** | `( ) [ ] { } \| ‖ ⟨ ⟩ ⌊ ⌋`、分数线、根号、∑ ∏ ∫ ∮、向量箭头、帽子、波浪、上下大括号 |
| T3 内置 KaTeX 字体 | 兜底 | 编进 exe 的 20 个 KaTeX 字体（SIL OFL 1.1，实测 20 个 TTF 共 501.6 KB） | `∂ ⋯ ∘ ℝ ℕ 𝓝` 等手写字体没有的罕见符号 |

判定顺序：**是结构件 → T2；否则手写字体有这个字 → T1；否则 → T3**。

- "手写字体有这个字"必须显式查字形表（`FontFace::has_glyph`）。不能依赖 `rasterize` 自动跳过：现有实现对缺字会画出豆腐块（见 §3 坑 ②）。
- 缺字时先做一次等价替换再判 T3，让尽量多的符号来自手写字体：`−`(U+2212)→`-`、`∗`(U+2217)→`*`、`′`(U+2032)→`'`（试验中验证过，楷体因此能自己画出减号和撇号）。另外两个建议实现时试一下、目检确认再加：`∘`(U+2218)→`°`（`90^\circ` 的度数圈）、`⋯`(U+22EF)→`...`。
- **等价替换的触发条件要放宽**（R1）：不只在"缺字"时替换，**手写字形的推进宽度明显超出 RaTeX 预留框时也替换**。实测楷体 / 宋体的 `−`(U+2212) 是 1 em 全角，而 KaTeX 只给它留 0.778 em，直接画会压到后一个字符上；换成半角 `-` 立刻正常。判据：`hand.glyph_width(ch) / em > 预留宽 × 1.25` 且存在半角等价字符 → 先替换再重新量一次宽度。
- **T1 字形必须做横向适配**（R1，原稿遗漏，直接决定"与正文混排协调"这条验收）：DisplayList 给的是 **KaTeX 字体**的 advance，手写字体的 advance 与之不等（实测：楷体 / 宋体把 ASCII 全做成 0.5 em 等宽、`−` 做成 1 em；Segoe Print 的数字 0.73 em 对 KaTeX 的 0.5 em，宽 46%）。位置是固定的、字形若按 `item.x` **左对齐**画，就会互相叠墨——`b^2-4ac`、`2a`、`x^{-1}` 这些高频片段首当其冲。做法见 §5.4.1（预留框内居中 + 超宽缩这一枚字形），判据数据见附录 D。
- **一致性规则**：一个公式里只要出现了会变高变大的括号（`\left( \right)`、矩阵、方程组），这个公式里**所有**圆括号和方括号都改用手绘，避免一半手绘、一半字体两种风格混在一起。花括号 `{ }` 不在此列（`\left\{` 本身就是伸缩括号，自然走手绘）。**这条规则的判定必须在规划阶段做完并记进 `FormulaPlan.stretchy_delim`**（见 §5.4），逐字形判不出来。
- 对比效果见附录 B：同一道方程组，括号取自字体显得生硬、和两行内容不配套；换成手绘笔画才是手写该有的样子。

### 2.3 太宽的公式

"太宽" = 公式自然宽度超过它所在位置的可用宽度（页面去掉左右边距，或文字区域去掉边距）。**先折行，折完还宽再缩小**：

1. **按需折行**：在顶层的"关系符前"（`= ≠ < > ≤ →` 等）和"二元运算符前"（`+ − ×` 等）断开；行首负号、`x^{-1}` 这类上标里的负号不算二元运算符，不在那里断。续行对齐到首行第一个关系符的后面（这是手写推导的常见习惯；首行没有关系符就缩进一段）：

   ```
   (a+b)^2 + c = a^2 + 2ab
                + b^2 + c
   ```

   一个断点都没有的公式不折行，直接进入缩小。
2. **自动缩小**：折行后最宽的一行仍放不下 → 整体等比缩小，最小缩到 60%。
3. 两步做完仍放不下 → 保持 60%，超出部分被裁掉，并给出提示"公式太宽，已折行并缩到 60% 仍放不下，建议拆成几条"。

### 2.4 太高的公式

- **正文里**：公式所在的那一行自动变高（分式、上下限、矩阵会把上下相邻的行推开），后面的内容整体下移，分页照常。单行高度超过一页时截断并提示。
- **文字区域里**：区域高度不变时，超出部分按现有规则裁掉。编辑器在公式输入确认后调用"测量"命令，内容放不下就自动把区域高度增大到刚好放下（不超出页面），宽度不变。

### 2.5 写错的公式

- 解析失败的公式**原样显示源码**（含 `$`，按普通文字排），整篇渲染照常进行；
- 渲染接口返回诊断列表，前端在顶部显示一条可关闭的提示："有 2 处公式无法识别"，展开可看每处的位置和中文原因；
- 导出照常进行（所见即所得）。

### 2.6 在 Word 里怎么用（docx 导入）

- 公式源码直接写在段落文字里（如 `$E=mc^2$`），导入后自动识别；`{{…}}` 高亮标签照常可用，单层的 `{ }` 与标签语法不冲突。
- 注意：LaTeX 里连续两个左花括号（如 `\frac{{a}}{{b}}`）会被当成标签起始而吃掉，属于极端写法，文档里提一句即可。
- Word 自带的公式编辑器（OMML）**不识别**：现状是被当普通文字压平，本期不处理，另开 issue（见 §9 D5）。

### 2.7 应用内的公式入口

- 正文工具条、段落编辑器、区域编辑器三处各加一个"ƒ 公式"按钮 → 弹出公式对话框：输入框 + **实时手写效果预览** + 即时错误提示 + 常用模板点击插入（分式、根式、上下标、求和、积分、矩阵、方程组、希腊字母）→ 确定后在光标处插入 `$…$` 或 `$$…$$`；
- 含公式的文字区域，在区域列表里显示 ƒ 标记；
- 帮助弹窗加一节"公式怎么写"（语法、符号来源说明、Word 用法、常见错误）。

## 3. 已验证的事实（仓库外一次性试验，2026-12-04）

| 结论 | 依据 |
|---|---|
| RaTeX 能与本引擎一起编译 | 用 CI 同款 stable 工具链；只新增 7 个 crate（`ratex-types / font / lexer / parser / layout / katex-fonts` + `regex-lite`），无重复版本 |
| 排版能力够用 | 20 条覆盖 issue 全部类型的公式排版正确（求根公式、求和、积分、矩阵、方程组、向量、嵌套括号…） |
| 足够健壮 | 65 条异常 / 边缘输入：0 panic、0 卡死；17 条真错误返回了明确信息（多数带出错位置）；嵌套过深有递归上限保护；5000 项连加 101 ms、2 万字符单行 176 ms |
| 足够快 | debug 构建下单条 parse + layout 85~630 µs |
| 体积可接受 | release exe 增量约 1.6 MB（含 501.6 KB 内嵌字体和试验代码本身，实际略小） |
| 许可清楚 | RaTeX 为 MIT；内嵌字体 OFL 1.1，可随软件分发，需保留许可声明 |

**试验暴露、实现时必须处理的 6 个坑**

1. **结构件不能换成手写字体**：把 `√` 换成楷体的根号后，根号与上横线脱节；大号括号、∑ ∫ 换成手写字体后尺寸不对，和上下限对不上。→ 这就是 T2 手绘笔画存在的原因。
2. **`FontFace::rasterize` 缺字会画豆腐块**：`docs/05-symbol-shapes.md` 写的"静默跳过"与实际不符——`outline()` 返回 `None` 时才跳过，但楷体对缺字返回的是 `.notdef` 轮廓（实测 `𝐴` 画出 123 个像素）。→ 回退判断必须显式查字形表。
3. **超大尺寸被照单全收**：`\rule{10000em}`、`\hspace{1000000em}` 都能排版通过。→ 必须自己加上限。
4. **定界符行为不一致**：`\(…\)`、`\[…\]` 报错；外层再包一层 `$…$` 会被静默忽略。→ 自己剥壳，不要套娃。
5. **`\ce{}` 化学式需要额外的 mhchem 特性**（会引入 `fancy-regex`）。→ 默认不启用，给出"暂不支持化学式"的提示。
6. **手写字体与 KaTeX 的 advance 不一致**（二次评审新增）：位置由 DisplayList 固定，字形的墨宽却不匹配——楷体 / 宋体的 ASCII 全是 0.5 em 等宽、`−` 是 1 em，Segoe Print 的数字是 0.73 em 而 KaTeX 只留 0.5 em。不处理就会叠字或稀疏。→ §2.2 的"等价替换放宽" + §5.4.1 的横向适配，数据见附录 D。

**二次评审补充的实测数据（2026-12-04，同一环境）**

| 结论 | 依据 |
|---|---|
| 新增依赖恰好 7 个 | `ratex-types / font / lexer / parser / layout / katex-fonts` + `regex-lite`；`phf / phf_shared / siphasher / unicode-normalization / tinyvec` 本项目依赖树里本来就有，无重复版本 |
| KaTeX 字体必须沿用现有 `em_px()` 归一化 | 20 个字体 `units_per_em` 都是 1000，但 `ascent − descent` 从 0.932 em（Caligraphic）到 **3.000 em**（Size4）不等。沿用 `PxScale × extent/upem` 后实测 advance 与附录 A 逐位吻合：`[` 0.278、`{` 0.500、Size1 `(` 0.458、Size2 `(` 0.597、`∑` 1.444、`∫` 0.556、Size3 `(` 0.736、Size4 `{` 0.806、`√` 0.833（偏差 0.0%） |
| 超大尺寸确实没人管 | `\rule{10000em}{1em}` 排版通过、`validate_layout` 返回 `Ok(())`；65536 项上限只数条目、不看尺寸 → 坑 ③ 成立，必须自己上尺寸上限 |
| 定界符行为 | `\(x\)` 报 `Can't use function '\(' in math mode`；`$$x$$` 被 `strip_outer_math_delimiters` 静默剥壳 → 坑 ④ 成立 |
| 缺字确实画豆腐块 | 楷体对 `𝐴` `∂` `⋯` `∘` `ℝ` 全部 `glyph_id = 0` 但 `outline = Some`，`h_advance` 退化成 1 em → 坑 ② 成立，必须显式查字形表 |
| `DisplayItem` 的 `char_code` 已是 TTF 内码位 | `\mathbb{R}` 给 `0x52`（ASCII `R`）、`\mathcal{N}` 给 `0x4E`、`\alpha` 给 U+03B1、`\sqrt` 的 `√` 给 U+221A → 直接拿 `char_code` 在 KaTeX TTF 里光栅化就是对的，见 §5.4 的 T3 说明 |
| `align` / `aligned` 是单个 LayoutBox | `\begin{aligned} a &= b \\ &= c \end{aligned}` → 2.295 / 1.600 / 1.100，两行在同一基线坐标系里 → 多行公式不需要特殊处理，按一个盒子画即可 |

## 4. 总体数据流

```
文本（正文 / 段落 / 区域）
   │ ① 扫描：math_scan 切出  文字 | 公式（源码，行内 / 独立）
   ▼
   ② math_render::plan：公式 → FormulaPlan
        parse(AST) → [折行：顶层断点] → layout(DisplayList，em 单位) → [缩小]
        失败 → 记诊断（位置 + 中文原因），公式退回普通文字
   ▼
   ③ layout.rs 排版：公式 = 不可拆的行内盒子（宽 / 高 / 深取自计划）
        文字字符照旧逐字放置；行高按盒子的实际高、深自适应
   ▼
   ④ 绘制进分层布尔掩码
        T1 / T3 字形 → FontFace::rasterize
        T2 结构件   → shapes::Pen 手绘 → 写入同一张掩码
   ▼
   ⑤ 现有管线原样：perturb（逐笔画扰动 / 打印体直写）→ 合成页面 → PNG / PDF
```

模块落点：新增 `crates/core/src/core/math_scan.rs`（①）和 `math_render.rs`（② + ④）；`font.rs`、`shapes.rs`、`layout.rs`、`engine.rs`、`models.rs` 小改；Tauri 命令与前端各加一处。

整条链的入口只有一个开关：`params.math_enabled`（默认 `true`，见 §2.1 / §5.7）。关掉时 ① 不扫描、② 不规划、`layout` 传 `math = None`，等于这条流水线不存在——这也是"存量文档不受影响"与"出问题用户可自救"的统一落点。

## 5. 详细设计

### 5.1 依赖与版本（`crates/core/Cargo.toml`）

```toml
ratex-types       = { version = "0.1.16", default-features = false }
ratex-font        = { version = "0.1.16", default-features = false }
ratex-parser      = { version = "0.1.16", default-features = false }
ratex-layout      = { version = "0.1.16", default-features = false }
ratex-katex-fonts = "0.1.16"
```

- `default-features = false` 关掉 mhchem（省掉 `fancy-regex`）；五个 crate 必须同版本（同一仓库拆出来的）；
- 依赖增量：实测**恰好 7 个** crate（`ratex-types / font / lexer / parser / layout / katex-fonts` + `regex-lite`）；`phf / phf_shared / siphasher / unicode-normalization / tinyvec` 本项目依赖树里本来就有，无重复版本；
- MSRV：`cargo info ratex-layout` 显示 `rust-version: unknown`，仓库里也没有 `rust-toolchain.toml`、`Cargo.toml` 没有 `rust-version`，CI 用的是 `dtolnay/rust-toolchain@stable`。**以 CI 的 stable 为准**，别在文档里写死具体版本号（原稿的"RaTeX 要求 1.70+ / 本项目 1.92"两处都没有出处）。实施时第一步先 `cargo build -p handwrite-sim` 确认当前 stable 能编译 RaTeX 0.1.16；编不过就说明 RaTeX 用了更新的语法，此时在 `rust-toolchain.toml` 钉版本，而不是降 RaTeX；
- 升级 RaTeX 版本 = 需要重跑公式样张回归的变更，单独提交；
- 只改 `crates/core/Cargo.toml` 和 `Cargo.lock`。注意别把 `src-tauri/Cargo.toml` 的换行符噪音一起提交。

### 5.2 `font.rs`：补三个能力

现状：`FontFace` 只能 `load(path, size)`；缺字行为不可靠（坑 ②）。

```rust
impl FontFace {
    /// 从内存字节构造（内置 KaTeX 字体用；`name` 仅用于报错）。
    /// 收 `&[u8]` 而非 `Vec<u8>`：`ratex_katex_fonts::ttf_bytes` 返回
    /// `Cow<'static, [u8]>`，配 `FontArc::try_from_slice` 零拷贝，
    /// 不必为 500 KB 的字体再复制一份。
    pub fn from_bytes(bytes: &[u8], size: f32, name: &str) -> Result<Self, String>;

    /// 字体是否真的有这个字（显式查字形表；.notdef 或无轮廓都算没有）。
    pub fn has_glyph(&self, ch: char) -> bool;

    /// 基线到字形底部的距离（与 ascent 配对；公式行高自适应要用）。
    pub fn descent(&self, size: f32) -> f32;
}
```

`has_glyph`：`glyph_id(ch)` 不是 0 号字形，且 `outline(id)` 为 `Some`。实测楷体对 `𝐴 ∂ ⋯ ∘ ℝ` 就是"`glyph_id = 0` 但 `outline` 是 `.notdef`"，只看 `outline` 会判成"有这个字"（坑 ②）。

**`em_px()` 的 upem 归一化不许改**（R5）：KaTeX 20 个字体的 `units_per_em` 都是 1000，但 `ascent − descent` 从 0.93 em（Caligraphic）到 **3.0 em**（Size4）不等。`from_bytes` 建出来的 `FontFace` 必须继续走现有的 `em_px()`（`PxScale` 放大 `extent/upem` 倍），这样 1 em 才等于字号；实测归一化后各字形 advance 与附录 A 逐位吻合（`∑` 1.444、Size4 `{` 0.806、`√` 0.833，偏差 0.0%）。有人"顺手优化"掉这个修正系数，T3 字形会整体放大 1.17~3 倍。用单测钉死：

```rust
// 测试名英文、断言值绑定 RaTeX 0.1.16（与附录 A 一致）；升级 RaTeX 时按 §5.1 单独提交
#[test]
fn katex_glyph_advance_is_one_em_per_font_size() {
    let fonts = MathFonts::global(); // 示意：20 个字体只建一次
    // 1.444 em、0.806 em、0.833 em 均取自附录 A 的实测值
    assert!((fonts.advance_em("Size2-Regular", '∑') - 1.444).abs() < 1e-3);
    assert!((fonts.advance_em("Size4-Regular", '{') - 0.806).abs() < 1e-3);
    assert!((fonts.advance_em("Main-Regular", '√') - 0.833).abs() < 1e-3);
}
```

现有调用点一律不改行为（`rasterize` 保持原样）。正文缺字画豆腐块的存量问题另开 issue，不混进本期（修它会改变现有输出）。

### 5.3 `math_scan.rs`：把文字切成 文字 | 公式

```rust
pub enum Segment<'a> {
    Text(&'a str),
    /// `start`：在原文本中的字节偏移（诊断定位用）
    Math { src: &'a str, display: bool, start: usize },
}

/// 按 §2.1 的规则切分一段不含换行的文字。
pub fn scan(text: &str) -> Vec<Segment<'_>>;

/// 快速判断：文本里是否有公式（没有就完全走旧路径）。
pub fn contains_math(text: &str) -> bool;
```

实现要点：

- 单遍扫描的状态机；`scan` 与 `contains_math` 必须共用同一套判定，否则会出现"判断有公式、扫描却没切出来"的不一致（建议 `contains_math` 直接调 `scan`，或两者由同一个内部函数驱动）；
- 输入按 run 逐个处理，不在段落级别拼接；
- **`math_enabled = false` 时两者都不被调用**（调用方第一层判掉），这样"关开关 = 零成本回到旧路径"，不必在扫描器里加分支。

### 5.4 `math_render.rs`：规划与绘制（核心）

**公开接口**

```rust
/// 20 个内置 KaTeX 字体（FontFace::from_bytes），全局只建一次（OnceLock）。
pub struct MathFonts { /* … */ }

/// 一次规划的结果。尺寸单位为 em，绘制时乘字号换算成像素。
/// width / height / depth 是**生效后的整体尺寸**（已含缩小系数和续行偏移）。
pub struct FormulaPlan {
    pub width: f64,               // 整体宽（含续行偏移）
    pub height: f64,              // 整体基线以上
    pub depth: f64,               // 整体基线以下
    pub rows: Vec<DisplayList>,   // 折行后每行一个；未折行 = 1 个
    pub row_dx: Vec<f64>,         // 每行左端相对公式左端的偏移（续行对齐）
    pub row_base: Vec<f64>,       // 每行基线相对首行基线的偏移（向下为正）
    pub scale: f64,               // 自动缩小系数；1.0 = 未缩小
    /// 本式是否含伸缩定界符（`\left…\right`、矩阵、方程组、`\binom` 等）。
    /// **规划阶段算好，draw 直接读**——逐字形判不出来，见下方"stretchy_delim 怎么算"。
    pub stretchy_delim: bool,
    pub notes: Vec<MathNote>,     // 非致命提示：已折行 / 已缩小 / 仍放不下
}

pub enum MathError {
    /// RaTeX 报的语法错误 + 出错位置
    Parse(String, Option<usize>),
    /// 超过尺寸上限
    TooLarge(String),
    /// validate_layout 失败（RaTeX 自己的资源上限：输出项 ≤ 65536）
    Layout(String),
}

/// 规划。`avail_em` = 可用宽度（em）；None = 按自然宽度排。
pub fn plan(src: &str, display: bool, avail_em: Option<f64>, fonts: &MathFonts)
    -> Result<FormulaPlan, MathError>;

/// 绘制到掩码。`em` = 1 em 的像素数；`(origin_x, baseline_y)` = 基线左端；
/// `hand` = 该处手写字体；`steady` = 打印体（笔画不画抖动）。
#[allow(clippy::too_many_arguments)]
pub fn draw(
    plan: &FormulaPlan, em: f32, origin_x: f32, baseline_y: f32,
    hand: &FontFace, fonts: &MathFonts, pen_seed: u64, steady: bool,
    mask: &mut [bool], width: usize, height: usize,
);

/// 可选优化：公式里 KaTeX 没有的字符（如中文）的度量改用手写字体量出的值。
/// 不传时 RaTeX 对汉字按宽 1 em 留位，已够用。
fn fallback_metrics(src: &str, hand: &FontFace) -> Arc<HashMap<char, FallbackGlyphMetrics>>;

/// 诊断信息中文化。
pub fn friendly_error(err: &MathError) -> String;
```

**规划流程**

1. 剥壳：`\(…\)` → 行内，`\[…\]` → 独立。
2. 源码长度上限 2000 字节，超过 → `TooLarge`。
3. `ratex_parser::parser::parse(src)` → AST；失败 → `Parse(message, loc.start)`。`loc` 是源码里的字节偏移（试验里 `\frac{a}` 报 position 8、`x^` 报 position 1，与字节下标吻合），个别错误没有位置（`None`）。
4. 自然宽度排版一次：`ratex_layout::layout(&ast, &options)`，`options.style` 取 `MathStyle::Text` 或 `Display`。宽 / 高 / 深任一超过上限（宽 200 em、高或深 50 em）→ `TooLarge`（坑 ③）。
5. 给了 `avail_em` 且自然宽度超出 → 折行（附录 C.1）。
6. 最宽一行仍超出 `avail_em` → `scale = clamp(avail_em / 最宽行, 0.6, 1.0)`；还超出 → 记 `Overflow`。
7. 每行做一次 `ratex_layout::validate_layout`，失败 → `Layout`。
8. 算 `stretchy_delim`（R2）：把所有行的 `to_display_list` 结果扫一遍，任一项满足下列之一即置 `true`——
   - `GlyphPath { font, .. }` 且 `font` ∈ `Size1-Regular` … `Size4-Regular`；
   - `GlyphPath { font: "Main-Regular", char_code, .. }` 且 `char_code` ∈ 定界符集合 `( ) [ ] | ‖ ⟨ ⟩ ⌊ ⌋ ⌈ ⌉ { }`。

   **必须在 plan 阶段算、不能留给 draw 逐项判**：draw 处理到"这个括号"时，并不知道"这个公式里另有 `\left(\right)`"，只能按字形自身决定取 T1 还是 T2，结果就是附录 B 里"C 排"那种一半手绘、一半字体的观感——而那张图正是本文用来说明"必须手绘"的证据。一次线性扫描，成本忽略不计。

**公式里的中文**（如 `\text{已知 } a^2 + b^2 = c^2`）：KaTeX 字体没有汉字，这些字形在清单里带 `CJK-Regular` 字体名，**一律取自手写字体**。位置方面 RaTeX 有内置默认——汉字按宽 1 em、高约 0.92 em、深 0 留位，直接用就够（试验里的覆盖测试即如此）。想让度量和手写字体贴得更准，可用 `ratex_layout::layout_with_fallback_metrics` 传入手写字体量出的宽高（这条路径试验也验证过），属于可选优化。

**绘制**：逐项处理 `DisplayList`（em 单位、y 向下、基线在 `y = height`）。坐标换算：

```
px = origin_x + (item.x + row_dx[r]) × em × scale
py = baseline_y + (row_base[r] + item.y) × em × scale
字形字号 = em × scale × glyph.scale      // glyph.scale ∈ {1.0, 0.7, 0.5}：正常 / 上标 / 二级上标
```

| DisplayList 项 | 处理 |
|---|---|
| `Line` | 手绘横线（分数线、上横线、根号上横线） |
| `GlyphPath`，属于结构件 | 手绘笔画（§5.5；判定见附录 A） |
| `GlyphPath`，其他字符 | `hand.has_glyph(ch)` → T1（**必须按 §5.4.1 做横向适配**）；否则 T3 |
| `Path { fill: true }` | 先分类（箭头 / 双向箭头 / 帽子 / 波浪 / 上下大括号），再手绘；分不出来 → 按 KaTeX 路径原样填充 |
| `Rect` | `\boxed` 的四条边 → 手绘方框 |
| `Path { fill: false }` | 按 KaTeX 路径描边（少见） |

T3 细节：字体文件名 = `"KaTeX_" + item.font + ".ttf"`，字节来自 `ratex_katex_fonts::ttf_bytes`（返回 `Cow<'static, [u8]>`）；`item.font` 是不带 `KaTeX_` 前缀的名字（`Main-Regular`、`AMS-Regular`…），用 `ratex_font::FontId::parse` 转成 `FontId`。

**关于码位换算**（R9，实测修正原稿表述）：KaTeX 把字母轮廓存在 ASCII 码位上（数学斜体 𝑎 实际在 `a` 的位置；`\mathbb{R}` 的 `char_code` 是 `0x52`、`\mathcal{N}` 是 `0x4E`），而 `DisplayItem::GlyphPath.char_code` **给出的已经是这个"字体内码位"**，所以直接拿 `char_code` 在对应 KaTeX TTF 里光栅化就是对的。`ratex_font::katex_ttf_glyph_char(font_id, code)` 保留调用作防御（上游若改成 display 码位才生效），但**不要反过来把它当成必须的换算**去二次映射，否则 `\mathbb{R}` 会被画成普通 R。

同理，判 T1/T3 时"手写字体有没有这个字"要拿 `char_code` 转出来的字符去问 `has_glyph`——对 `\mathbb{R}` 会问到 `R`，这是**预期行为**（现实中没人手写 ℝ，画个手写 R 更符合"手写观感"）。用单测把这条固化，避免实现者自作聪明加 display 码位逻辑。

#### 5.4.1 T1 字形的横向适配（R1，新增）

位置由 DisplayList 固定，但**不能把字形左对齐怼到 `item.x`**：KaTeX 按自己的字体给 advance，手写字体的 ink 宽度与它不等，超出去就压到下一个字符。

```
reserved_em = ratex_font::get_char_metrics(font_id, char_code).width  // em，按基准字号量
hand_em     = hand.glyph_width(ch, em) / em                           // em，同样按基准字号量
size        = em × scale × glyph.scale                                // 这一枚字形的实际字号
if hand_em > reserved_em × 1.08 {
    size *= reserved_em / hand_em                                     // 只缩这一枚，下限 0.6 × 原字号
}
hand_px     = hand.glyph_width(ch, size)                              // 实际推进（已含 glyph.scale）
reserved_px = reserved_em × em × scale × glyph.scale                  // 预留框（同样含 glyph.scale）
dx = origin_x + (item.x + row_dx[r]) × em × scale + (reserved_px − hand_px) / 2
```

注意量纲：**判"超宽"时 `glyph.scale` 会约掉**（两边都乘同一个系数），但**算居中偏移时不能只乘一边**——上标 `scale = 0.7` 时漏乘会让偏移被放大 1.4 倍，表现为上标整体右移。这一条最容易在实现时写错，用 `x^{-1}` 这类用例目检一下就能看出来。

几点说明：

- **为什么居中而不是左对齐**：手写字体的左右侧边距普遍不对称，左对齐会让整条公式"左边挤、右边散"。居中之后即使 `hand_w < reserved` 也只是两侧留白均匀。
- **为什么缩字号而不是横向压扁**：横向压扁需要仿射变换，而 `FontFace::rasterize` 只吃等比 `PxSize`。而"同一公式里字号略有大小差异"本来就更像手写（现有 `font_size_sigma` 也是这个思路），代价最低。
- **和等价替换的分工**：`hand_w > reserved × 1.25` 且存在半角等价字符时优先走 §2.2 的替换（`−`→`-`、`∗`→`*`、`′`→`'`），替换完重新量宽度；替换不掉的（比如 Segoe Print 的数字）再靠缩字号兜住。
- **不需要适配的**：`\text{}` 里的汉字两边都是 1 em（手写字体也是 1 em），`√` / `∑` / `∫` 已经走 T2 手绘，都不在这个分支里。
- **验收样张必须覆盖**：`b^2-4ac`、`2a`、`x^{-1}`、`\frac{-b \pm \sqrt{b^2-4ac}}{2a}`（求根公式是叠字最容易暴露的一条）。判据数据见附录 D。

**错误信息中文化**（前缀匹配；下表是试验里出现的原文，实现时用测试固化实际返回值）

| RaTeX 原文 | 中文提示 |
|---|---|
| `Unexpected end of input in a macro argument` / `Expected '}', got 'EOF'` | 缺少右花括号 `}` |
| `Undefined control sequence: \x` | 不认识的命令 `\x` |
| `Expected group after '^'` | `^` 后面缺少内容 |
| `Expected '\right', got 'EOF'` | `\left` 没有对应的 `\right` |
| `Expected & or \\ or \cr or \end, got 'EOF'` | 环境缺少 `\end{…}` |
| `Expected 'EOF', got '\end'` / `Expected 'EOF', got '}'` | 多余的 `\end` / `}` |
| `Recursion limit exceeded` | 公式嵌套太深 |
| `\middle must be within \left and \right` | `\middle` 必须在 `\left` 和 `\right` 之间 |
| 其余 | 公式语法有误（附原文） |

### 5.5 结构件的手绘笔画（`shapes.rs` 开放一个 crate 内接口）

现状：`shapes::Pen` 是私有的；但 `shapes::shape_coverage(&ShapeSpec, page_w, page_h) -> Option<(usize, usize, usize, usize, Vec<f32>)>` **已经是 `pub`**，返回的就是"图形自身包围盒 + 覆盖率缓冲"，内部已经做了局部包围盒外扩、厚度 / 抖动夹取、平移到局部原点（`local_mask_box` + `render_pen`）。

所以这一节要做的只是**补一个入口，不另写一套**（R4）：`stroke_coverage` 做成薄封装——复用 `local_mask_box` / `render_pen` 的现有胶水，按 `PenStroke` 分派到 `pen.line` / `pen.sketch_line` / `pen.sketch` / `pen.cubic` / `pen.path` / `pen.ellipse` / `pen.brace` / `pen.bracket` / `draw_arrow`，**不要复制包围盒计算与坐标平移**：两份实现迟早分叉（一份忘了夹取厚度，就会出现超细断线或超粗墨块，而且只在降采样预览里看得出来）。

```rust
/// 一条手绘笔画。坐标为页面像素。枚举项可按实现调整，够用即可。
pub(crate) enum PenStroke {
    Line   { x1: f32, y1: f32, x2: f32, y2: f32 },           // 分数线、上横线
    Curve  { pts: Vec<[f32; 2]> },                            // 折线或圆滑曲线：括号、根号、∫、∑
    Arrow  { x1: f32, y1: f32, x2: f32, y2: f32, both: bool },// 向量箭头、可延伸箭头
    Brace  { x: f32, y: f32, w: f32, h: f32, above: bool },   // 上下大括号
    Corner { x: f32, y: f32, w: f32, h: f32, side: BracketSide, foot: bool }, // [ ] ⌊ ⌋ ⌈ ⌉
    Dot    { x: f32, y: f32 },                                // \dot \ddot
    Squiggle { x: f32, y: f32, w: f32, h: f32, hat: bool },   // 帽子 / 波浪
}

pub(crate) struct StrokeStyle {
    pub thickness: f32,   // 线宽：公式里 = 0.05 em，下限 1.6 px
    pub jitter: f32,      // 几何抖动：手写体 = 图形默认值的 0.4 倍；打印体 = 0
    pub seed: u64,
}

/// 以覆盖率（0..1）画出一条笔画，返回 (包围盒 x, y, w, h, 覆盖率)。
pub(crate) fn stroke_coverage(
    stroke: &PenStroke, style: &StrokeStyle, page_w: usize, page_h: usize,
) -> Option<(usize, usize, usize, usize, Vec<f32>)>;
```

`math_render::draw` 拿到覆盖率后，在包围盒内以 **0.35** 为阈值二值化写进布尔掩码。这张掩码就是字形所在的样式层掩码，所以逐笔画扰动、颜色、打印体、裁剪都是现成的，不需要新通道。

实现方式：复用 `render_pen` 里的构造逻辑（建 `Pen`、设线宽 / 种子 / 抖动），按 `PenStroke` 分派到现有的 `pen.sketch_line`、`pen.sketch`、`pen.brace`、`pen.bracket`、`pen.cubic`、`pen.ellipse`、`draw_arrow`。**不新增笔刷算法。**

`Pen::cubic` 是 9 参：`cubic(p0, c1, c2, p1, thickness, amp, taper, u0, u1)`。`u0` / `u1` 是笔压相位区间，**同一笔画拆成多段曲线时必须首尾相接**（下一段的 `u0` 取上一段的 `u1`），否则接缝处会出现粗细突变——根号（斜+底+上横）和圆括号（上弧+下弧）最容易踩。`taper` 取 0.15~0.3；一条结构件建议 1~3 段，段数多了反而抖。

两个取值的理由：

- 几何抖动取默认值的 0.4 倍——掩码随后还会过一遍现有的逐笔画扰动（每个连通块旋转 / 平移），两处都开满会抖过头。
- 线宽下限 1.6 px、阈值 0.35——预览是降采样渲染，公式里 `0.05 em` 的线会细到 1 px 出头，不下限就会断线。

**每种结构件的画法**（"预留框" = RaTeX 给这个字形留的位置：左端在 `x`、宽 = 字形步进、上沿到基线上方 `height`、下沿到基线下方 `depth`；度量取自 `ratex_font::get_char_metrics(FontId, code)`）

| 结构件 | 笔画 |
|---|---|
| 分数线 / 上横线 | `Line`，两端各缩进 0.02 em |
| 根号 | `Curve`：中上 → 左下 → 底部 → 与上横线相接；线略粗。上横线单独一条 `Line` |
| 大号圆括号 | `Curve`：3~5 个控制点的弧，顶端向内收口 |
| 方括号、取整符号 `⌊ ⌋ ⌈ ⌉` | `Corner` |
| 花括号（伸缩）、上下大括号 | `Brace`（复用 `pen.brace`）；上下大括号尖朝下 / 朝上，标注侧留空 |
| ∑ | 折线：横 → 斜 → 横，连成一笔 |
| ∏ | 两竖一横 |
| ∫ / ∮ | `Curve`：S 形长弧；∮ 在中部加一个小圈（`pen.ellipse`） |
| `\vec` | 短 `Arrow` |
| `\overrightarrow` / `\overleftrightarrow` | 长 `Arrow`，`both` 区分单 / 双向 |
| `\widehat` / `\widetilde` | `Squiggle` |
| `\bar` `\hat` `\tilde` `\dot` `\ddot` | `Squiggle` / `Dot`，画在预留框的上部约 14% 处 |
| `\|` `‖`、`⟨ ⟩` | `Line` / 三点 `Curve` |

试验里圆括号和 ∫ 是用折线近似画的，放大看有棱角；正式实现走圆滑曲线（`pen.cubic`），这是 T4 的主要调参内容。

### 5.6 `layout.rs` 接入：公式 = 不可拆的行内盒子

**原则：不含公式的段落，代码路径和随机数消耗完全不变。**

`StyledLine` 现状就是"墨迹裁剪掩码 + 相对偏移"，所以高盒子不需要新的数据形态，只需要两处扩展：行占用的**高度**、以及按行盒切带。

改动清单：

1. **新函数承载实现，旧签名变成薄封装**（约 20 处测试调用点不用动）：

   ```rust
   pub struct MathCtx<'a> {
       pub fonts: &'a MathFonts,
       pub diag: Vec<MathDiagnostic>,   // 解析失败的公式
       pub seed: u64,                   // 手绘笔画的种子来源
   }

   pub fn layout_paragraph_with_math<'f>(/* 同原参数 */, math: Option<&mut MathCtx<'_>>) -> Vec<StyledLine>;
   pub fn layout_paragraphs_with_math<'f>(/* 同原参数 */, math: Option<&mut MathCtx<'_>>) -> Vec<StyledPage>;

   // 旧签名保留，内部传 None —— 行为与现在完全一致（不识别公式）
   pub fn layout_paragraph_styled<'f>(/* … */) -> Vec<StyledLine>;
   pub fn layout_paragraphs_styled<'f>(/* … */) -> Vec<StyledPage>;
   ```

   `math = None` 时一律不识别公式，`$` 是普通字符——所以旧测试即使文本里带 `$` 也不会变。

2. **解析阶段**：逐 run 的文字先过 `math_scan::contains_math`；没有公式 → 走原来的逐字符循环；有 → 按 `scan` 的结果，公式压成一个 `ResolvedChar`，用新增字段 `math: Option<Arc<FormulaPlan>>` 携带计划（其余字段照填，`ch` 用占位符）。解析失败 → 不生成公式项，记一条 `MathDiagnostic`，`$…$` 源码按普通字符压入。首次规划用自然宽度（`avail_em = None`）。

3. **放置阶段**：主循环里，取到 `resolved_chars[i]` 之后加一个分支（在通用的禁则判断之前）：

   ```rust
   if let Some(plan) = &sc.math {
       let em = sc.font_size;
       let limit = width_f - params.right_margin;
       let natural = plan.width as f32 * em;
       // 行内已有内容且放不下 → 换行；公式项不消费，下一轮重新处理
       if i > line_start_i && x + natural > limit {
           break;
       }
       // 到了行首还放不下 → 折行 + 缩小后重新规划
       let plan = if x + natural > limit {
           ctx.replan(sc, (limit - x) / em).unwrap_or_else(|| plan.clone())
       } else {
           plan.clone()
       };
       placed.push(Placed { math: Some(plan), x, y, line: line_ys.len() - 1, /* … */ });
       x += /* 新计划的宽 */ + sc.word_spacing;
       i += 1;
       continue;          // 不抽随机数：公式内部不做字号抖动、不参与错字
   }
   ```

   `x` 照常前进，所以右对齐 / 居中的现有逻辑自动生效（居中计算里公式项的宽度取计划宽）。

4. **行高补偿**（放置循环之后的一遍后处理）。从 `placed` 里算每行的超出量：

   ```
   # 独立公式（$$…$$）：
   above[k] = max(0, 公式高 × em − 字体 ascent)
   below[k] = max(0, 公式深 × em − 字体 descent)
   final_y[k] = y[k] + Σ(j<k) (above[j] + below[j]) + above[k]

   # 正文：above / below 都不参与行距，基线不动（公式允许溢出到行间空白，
   # 画布额外留 top/bottom padding 防裁切）。
   # 文字区域（MathCtx.region = Some）：保持上面的完整撑高（自由盒子 + 自动撑高）。
   ```

   绘制阶段用 `final_y[k]`；画布高度加上总的超出量。不含公式的段落里所有 `above` / `below` 为 0，`final_y` 就是 `y`。

5. **`StyledLine` 加一个字段**：

   ```rust
   pub struct StyledLine {
       pub mask: Option<Vec<bool>>,
       pub offset: f32,
       /// 该行占用的纵向高度（含公式撑高的部分）；无公式的行 = line_spacing。
       pub advance: f32,
       pub layers: Vec<StyledLayer>,
   }
   ```

6. **含公式的段落改用"按行盒切带"**，不含公式的段落切带代码保持原样：

   ```
   行盒：top[k] = final_y[k] − above[k]      bottom[k] = final_y[k] + 字号 + below[k]
   分界：bound[k] = k == 0 ? 0 : (bottom[k−1] + top[k]) / 2
   第 k 行的带 = 窗口 [bound[k], bound[k+1]) 内有墨迹的行的首尾 s0 / e
   StyledLine { offset: s0 − top[k],  advance: top[k+1] − top[k] }     // 末行 advance = line_spacing + above + below
   ```

   为什么不能沿用现有的"按带起点对齐行中线"的切法：现有逻辑里一条带归哪一行取决于它的起点离哪条行的中线近，对普通文字够用；但高公式的墨迹带会一直延伸到下一行的中线以下，被记到下一行后偏移量被夹取，就会错位。按行盒切，任何一条带无论记到哪一行，落点都精确（下面第 7 点的堆叠规则保证了这一点）。

7. **堆叠与分页**（`layout_paragraphs_with_math`）。`advance` 在旧路径下恒等于 `line_spacing`，数值不变。但含公式时要注意：`offset` 是相对"本行盒顶"的，而盒顶在段落坐标系里逐行下移，所以**跨页后不能简单把 `draw_y` 重置成固定值**，要用"跨页累计 + 页内基准"：

   ```rust
   let mut abs_y = lead;         // 跨页不重置：当前行盒顶在段落坐标系里的位置
   let mut page_base = lead;     // 本页第一行的盒顶
   for line in lines {
       // 行盒高 = advance − (line_spacing − 字号)；盒底超出版心才分页
       if 页内已有墨迹 && top_margin + (abs_y - page_base) + 行盒高 > height - bottom_margin {
           出页;
           page_base = abs_y;
       }
       let row0 = top_margin + (abs_y - page_base) + line.offset;
       // …写入各层掩码（与现在相同）…
       abs_y += line.advance;
   }
   ```

   旧路径下 `abs_y − page_base` 恰好是"本页第几行 × line_spacing"，与现在的行为一致。高公式贴着页底时会先分页，不会被裁掉半截。

8. **纯文本路径（`layout_text`）不改**：含公式的纯文本转成段落走段落路径（`split('\n')`，每段的 `first_line_indent` 置 0）。两条路径的首行起点本来就一致（`first_line_y() = top_margin + line_spacing − font_size`，段落路径的 `top_margin + lead` 同值）；但**两条副作用必须处理**，见第 10 点。

9. **新旧两条切带 / 分页路径必须共存，不合并**（R3）：

   - `math = None`（或 `math_enabled = false`）→ **原代码原样**：`offset = clamp(s0 − yk, off_min, off_max)`、`draw_y += line_spacing`。这是"不含公式逐字节不变"的唯一保证；
   - 含公式 → 新路径：`offset = s0 − top[k]`（窗口切带后天然满足 `0 ≤ offset < advance`，**不要 clamp**）、`advance = top[k+1] − top[k]`。

   两者可以共用一个函数，但必须由 `math.is_some()` 选择公式，而不是"统一改成新公式"。原因是老路径那两个 clamp（`off_min = −0.85×字号 − 0.25×行距`、`off_max = 0.8×行距`）正在给存量文档里带上标 / 重音符 / 下划线的行做限位——统一改掉，这些行会整体位移，哈希回归立刻红。

10. **纯文本转段落的两条副作用**（R3，写进 CHANGELOG）：

    - **随机流会变**：`layout_text` 是**无条件**采样 `line / font / word` 三个正态分布（`yj`、`size`、`word_noise` 都直接 `sample`），段落路径是 `sigma > 0` 才采样。所以"给一段纯文本加一个公式"会让**全文**抖动随机流变化。这不是 bug（新功能），但用户会来报"我只加了个公式，整篇笔迹都变了"——CHANGELOG 要写清楚。
    - **`stalled` 语义要保住**：`engine.rs` 的纯文本分页循环带 `stalled` 判定（文本区过小 → `TextAreaTooSmall`），转段落路径后要显式迁移：段落路径返回非空页即视为未 stall；文本非空但一页都没排出墨迹 → 同样报 `TextAreaTooSmall`，而不是无限追加空白页。

11. **`layout_paragraph`（非 styled，返回 `(mask, offset)`）不承载公式**：它只返回二元组，会把 `advance` 丢掉，而 `layout_page` / `layout_paragraphs` 都复用它。公式只走 `layout_paragraph_styled` / `layout_paragraphs_styled` 的新变体；这两条老入口传 `math = None`，行为不变。

**随机数与可复现性**：项目有"同 seed 预览 = 导出"的回归测试。公式规划是确定性的，不消耗排版随机数；手绘笔画的抖动用独立的 `pen_seed`（由 `MathCtx.seed` 与公式位置哈希得到）。所以同 seed 的可复现性保持不变。

### 5.7 `engine.rs`：诊断出参与区域

- `models.rs` 新增：

  ```rust
  #[derive(Debug, Clone, serde::Serialize)]
  pub struct MathDiagnostic {
      pub region: Option<usize>,  // None = 正文；Some(i) = 第 i 个文字区域
      pub para: usize,            // 段落下标（排版阶段还没分页，所以没有页码）
      pub col: usize,             // 公式在段落文本中的字节偏移
      pub src: String,            // 公式源码（截断到 80 字符）
      pub message: String,        // 中文原因
  }
  pub struct RenderDiagnostics { pub math: Vec<MathDiagnostic> }
  ```

- `generate_pages_with` 增加入参 `diag: &mut RenderDiagnostics`，把 `MathCtx` 逐级传给 `main_page_masks` 和区域排版。`DefaultEngine::render_preview` / `render_pages` 这两个 trait 方法签名不变，内部用一个丢弃的诊断接收器；新增带诊断返回的变体供 Tauri 用：

  ```rust
  pub fn render_all_pages_preview_with_diag(params, seed)
      -> Result<(Vec<RgbaImage>, RenderDiagnostics), EngineError>;
  ```

  现有 `render_all_pages_preview` 保留为薄封装。
- `models.rs` 再加一个开关 `math_enabled: bool`，`#[serde(default = "default_true")]`（旧预设 JSON 不写该字段时按 `true` 处理，保持向后兼容）。`false` 时 `MathCtx` 直接给 `None`，整条管线退化成原路径——这是 §2.1 那条"存量文档不被 `$…$` 误伤"的实现落点，也是出问题时用户可自救的开关。
- 正文纯文本 `params.text` 含公式 → 转段落路径；区域纯文本同理。区域仍是单页排版、4 倍画高后裁回盒内（现状不变）。**转换只发生在"含公式 && math_enabled"时**，其余一律走原路径（§5.6 第 9、10 点）。
- 区域的行距收敛（`region_local_params` 里按字符数估行数）遇到公式源码会高估行数、把行距压得过紧。含公式时按"公式自然宽度 ÷ 字号"折算等效字数。
- 预览降采样（`scaled_params_for`）不需要改：字号与宽度等比缩小，"可用宽度折合多少 em"不变，折行点在预览与导出之间一致。

### 5.8 Tauri 命令（`src-tauri/src/main.rs`、`params.rs`）

| 命令 | 变化 |
|---|---|
| `render_preview` | 返回值从 `PngPage[]` 变为 `{ pages: PngPage[], warnings: MathDiagnostic[] }`。唯一调用点是 `src/store.ts` 的 `doRender()` |
| `render_formula_preview`（新增） | 入参 `(src, display, font_path, font_size, fill)` → 用指定手写字体在白底上渲染单条公式，返回 PNG（缓存目录 + asset 协议）和 `warnings`。公式对话框的实时预览用 |
| `measure_regions`（新增） | 入参 `UiParams` → 返回每个含公式区域"内容实际需要的高度"（px，原始参数坐标系）。前端据此自动撑高区域 |
| `export_files` / `export_pdf` | 不变（诊断沿用最近一次预览的结果） |

### 5.9 前端

- `src/api.ts`：`renderPreview` 返回类型、`MathDiagnostic`、`renderFormulaPreview`、`measureRegions`。
- `src/store.ts`：`doRender()` 接 `{ pages, warnings }`，`warnings` 存进 `store.mathWarnings`。
- 新组件 `FormulaDialog.vue`：输入框（等宽字体）+ 实时预览（防抖 200 ms）+ 错误提示行 + 模板按钮组；确认后向当前编辑器插入文本，沿用现有的 `document.execCommand("insertText")` + `syncDomToStore()` 方式。
- ƒ 按钮插入点：`TextEditorModal.vue` 工具栏、`ParaEditor.vue` 工具栏、`RegionTextEditor.vue` 工具栏。
- 警告条：仿 `ErrorBanner.vue` 新增可关闭的 `MathWarningsBanner.vue`，**不阻断渲染**。
- `RegionList.vue`：`regionLabel` 里给含公式的区域加 ƒ 标记。
- 区域自动撑高：区域编辑器公式确认后调 `measureRegions`，若 `needed_h > h` 则 `h = min(needed_h, 页高 − y)`。
- `HelpModal.vue`：新增"公式"小节（语法简表、符号来源说明、Word 用法、常见错误、怎么关掉）。
- `types.ts`：`UiParams` 只加一个可选字段 `mathEnabled?: boolean`（缺省视为 `true`，旧工程文件不带该字段也能打开）。开关控件放 `ParamsPanel.vue` 的"高级"分区，标签"识别 `$…$` 公式"，默认开，改动后触发 `doRender()`。
- `src-tauri/src/params.rs`：把 `mathEnabled` 映射到 `HandwritingParams.math_enabled`；`save_preset` / `load_preset` 原样往返（旧文件缺字段 → 默认 `true`）。

### 5.10 打包与文档

- `packaging/fonts-README.txt` 追加两段：① 软件内置 KaTeX 字体（SIL OFL 1.1），仅用于公式里手写字体缺失的符号；② OFL 许可全文（`ratex-katex-fonts` crate 的 `fonts/OFL.txt` 与 `fonts/FONT_NOTICE.txt` 直接抄，别自己改字）。四个打包点都已拷贝这个文件，**不新增文件**。
- `README.md`：功能列表加"LaTeX 公式"；"与 Python 版的差异"表里把公式标为 Rust 版先行。
  **README 第 235 行"仓库与发布包不包含任何字体文件"是产品的明确承诺**（为规避手写体商业字库的版权风险），内嵌 20 个 KaTeX 字体（实测 501.6 KB）等于改这条承诺 → **需要项目负责人明确签字**（§9 D1）。签字后的表述建议："不包含任何**手写**字体文件；公式兜底用的 KaTeX 数学字体随程序内置（SIL OFL 1.1，版权声明见 `fonts-README.txt`）"。
- `docs/03-licensing.md`：登记 RaTeX（MIT）与 KaTeX Fonts（OFL 1.1）。**顺带修准这份文档本身**——它现在还在讲 Slint、GPLv3（"当前选择：GPLv3 + MIT"），而项目早已换到 Tauri、`crates/core/Cargo.toml` 声明 MIT。在过期文档上继续叠条目只会让后来的人更糊涂。
- `CHANGELOG.md`：除了新功能，必须写清两条**行为变化**——① `$…$` 现在会被识别为公式（存量文本里成对的 `$` 会变样，可用 `math_enabled` 关掉）；② 含公式的纯文本会切换到段落排版路径，全文抖动随机流随之变化（见 §5.6 第 10 点）。
- `docs/05-symbol-shapes.md` 第 78、363 行关于"缺字静默跳过"的描述与实际不符（实测 `rasterize` 对缺字会画 `.notdef` 豆腐块，坑 ②），顺手改准（只是文档）。

### 5.11 零回归保证（验收硬指标）

1. 现有测试全部通过：`cargo nextest run -p handwrite-sim`、前端测试、`cargo clippy --workspace --all-targets -- -D warnings` 零警告。
2. **新增哈希回归**：固定 seed，若干份不含公式的参数（正文纯文本 / 段落 / 区域 / 混合），把渲染输出的哈希写进测试；改动前后必须一致。
3. `Cargo.lock` 的差异只涉及 RaTeX 相关条目。

## 6. 任务拆解与里程碑

| # | 任务 | 内容 | 估计 |
|---|---|---|---|
| T0 | 准备 | 分支 `feature/latex-formula`；加依赖；更新 `Cargo.lock`；记录哈希回归基线（§5.11 第 2 点） | 0.25 天 |
| T1 | `font.rs` | 5.2 的三个能力 + 单测 | 0.25 天 |
| T2 | `math_scan.rs` | 5.3；用例覆盖成对 / 落单 / 转义 / 紧邻空白 / 紧邻数字 / 跨 run / `$$` 跨段落 | 0.5 天 |
| T3 | `math_render.rs` 规划 | parse、上限、中文回退度量、`stretchy_delim`、错误中文化；单测断言宽高（如求根公式 Display 样式：宽 8.92、高 1.59、深 0.69 em） | 1 天 |
| T4a | **M1 前置预检**（新增） | 只做 3 类结构件（根号 + 上横线、`cases` 大括号、∑ 带上下限）× 2 款字体出对比图。**观感不过关就在第 3 天改路线**：结构件退回 KaTeX 字形，只保留"字母数字用手写"，本方案的其余部分（扫描、排版、分页、诊断、导出）全部照用。不要拖到第 8 天 | 0.5 天 |
| T4 | `shapes.rs` 笔画接口 + 结构件画法 | 5.5；每种结构件一个样例 + `Pen::cubic` 接缝/笔压调参。**观感调参是这个任务的主要耗时** | 3~4 天 |
| T5 | `math_render.rs` 绘制 | 三层判定 + Path 分类（附录 C.2）+ **T1 横向适配（§5.4.1）** | 1.5 天 |
| — | **M1：引擎能画** | 交 20 条样张（`cargo run -p handwrite-sim --example formula_demo`），**用项目默认的真实手写字体看效果，观感通过后再继续** | |
| T6 | 折行 + 缩小 | 附录 C.1；用例覆盖各断点类型、续行对齐、缩放系数、无断点 | 1 天 |
| T7 | `layout.rs` 接入 | 5.6。单项里工作量最大：行高补偿、按行盒切带、**新旧两套 offset 共存**、分页、纯文本转段落 + `stalled` 语义 | 2.5~3 天 |
| T8 | `engine.rs` | 5.7（含 `math_enabled`）；预览 / 导出一致性测试扩展到含公式的参数 | 1 天 |
| — | **M2：应用内可用** | 正文、段落、区域里写公式，预览与导出一致 | |
| T9 | Tauri 命令 + 前端 | 5.8、5.9 | 2 天 |
| T10 | 打包与文档 | 5.10（含 README 承诺表述、`docs/03-licensing.md` 修准） | 0.5 天 |
| T11 | 回归与收尾 | 哈希回归、端到端、CHANGELOG | 1 天 |
| — | **M3：可发布** | 提测 → 修复 → 合并 | |
| | **合计** | | **约 14~16 天；按 15 ± 3 天安排（原估 10~11 天，二次评审上调，理由见下表）** |

工期上调的构成（相对原估）：T4 +1.5~2 天（15 类结构件走圆滑曲线 + 逐类目检，原估 2 天不足以覆盖观感调参）、T7 +1 天（两套切带/分页路径共存比"改一套"更费工，但这是零回归的前提）、T5 +0.5、T8 +0.5、T9 +0.5、T10 +0.25、T11 +0.5，新增 T4a 0.5。硬件条件好的话按 14 天，观感调参反复的话按 18 天。

实施约定（沿用项目现有规范）：中文注释、英文测试名；提交信息用 conventional commits + 中文描述；对外动作（回复 issue、推送、合并）须项目负责人明确同意。

## 7. 测试与验收

### 7.1 单元测试（Rust；系统字体缺失时跳过）

- `math_scan`：§2.1 每条规则一个用例。
- `math_render::plan`：20 条标准公式排版成功且宽高符合断言；错误公式返回带位置的中文信息；超长 / 超宽返回 `TooLarge`；任意输入不 panic。
- `stretchy_delim`（R2）：`\left(\frac{a}{b}\right)` → `true`；`(a+b)` → `false`；含伸缩括号的公式里**普通 `(` 也必须走 T2**（附录 A 规则 4）；矩阵 / `\binom` / `cases` 各一例。
- `FontFace` 的 upem 归一化（R5）：§5.2 那条断言（`∑` 1.444、Size4 `{` 0.806、`√` 0.833 em）。
- T1 横向适配（R1）：给定手写字体与预留框，断言"居中 + 超宽缩字号"后**相邻字形墨迹包围盒不相交**——用 `b^2-4ac`、`2a`、`x^{-1}` 三条构造，别只断言宽度数值。
- 结构件判定：附录 A 每一行 → 预期处理方式。
- Path 分类：7 类路径各自判定正确。
- 折行 / 缩小：断点选择、续行偏移、缩放系数。
- `layout`：行内公式与相邻文字基线对齐；**正文里公式不改变行距与基线**（允许溢出到行间空白），
  文字区域仍按公式撑高；不含公式的段落输出与旧实现逐字节一致；**`math_enabled = false` 时含 `$` 的段落也与旧实现逐字节一致**。
- `layout_paragraph`（非 styled）：文本含 `$…$` 时输出与改造前逐字节一致（它不承载公式，见 §5.6 第 11 点）。
- `engine`：含公式的参数，预览（降采样）与导出（全分辨率）观感一致；同 seed 两次渲染一致；区域里的公式被正确裁剪；纯文本转段落路径下"文本区过小"仍报 `TextAreaTooSmall`。

### 7.2 样张目检（M1 门槛，人工）

`crates/core/examples/formula_demo.rs`（与现有 `shapes_*_demo.rs` 同目录）输出样张，覆盖 issue 提到的全部类型 × 2 款字体（一款西文手写体 + 一款中文手写体）。验收标准：

- 字母、数字来自手写字体；
- 括号、根号、分数线、∑ ∫、箭头、帽子是手绘笔画，与内容衔接自然，无脱节、无错位；
- 观感与附录 B 的试验样张相当或更好。

### 7.3 端到端（应用内）

1. 正文段落里写 `$…$` → 预览出现公式；
2. 文字区域里写 `$$…$$` → 区域自动撑高；
3. 公式对话框输入错误源码 → 显示中文错误；插入后顶部出现警告条，公式原样显示；
4. 超宽公式 → 折行；再宽 → 缩小；出现提示；
5. 导出 PNG 与 PDF，与预览一致；
6. 打开改动前的预设，渲染结果与改动前一致（哈希回归）；
7. Word 文档里写 `$…$` → 导入后识别；
8. 关掉 `math_enabled` 后重新渲染同一份含 `$` 的预设 → 与改动前的版本逐字节一致（哈希回归的端到端版）；
9. 含公式的纯文本（`params.text`）→ 公式正常出现，同时检查**公式前后的普通行**没有错行、没有丢行（转段落路径的副作用，§5.6 第 10 点）。

## 8. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 手绘结构件观感不自然（生硬、与字重不配、和内容脱节） | **高——决定功能成败** | T4 排在 M1 门槛之前，并加 0.5 天 T4a 预检（只做 3 类结构件）；线宽、抖动幅度做成常量便于调；括号、根号、积分号用三次贝塞尔；先看样张再往下做。**预检不过就改路线**（结构件退回 KaTeX 字形） |
| T1 字形墨宽 ≠ KaTeX 预留 advance（叠字 / 稀疏） | **高——同属"观感"验收** | §5.4.1 居中 + 超宽缩字号 + 放宽等价替换；M1 样张必须含 `b^2-4ac`、`2a`、`x^{-1}`；单测断言相邻字形墨迹不相交（§7.1） |
| 行高补偿 / 切带改动波及存量排版 | 中 | 不含公式走原路径 + 哈希回归；含公式走独立的按行盒切带；**新旧两套 offset 公式共存不合并**（§5.6 第 9 点） |
| 公式识别默认常开改变存量文档语义 | 中 | `math_enabled` 开关（§2.1 / §5.7）；CHANGELOG 头条写明 |
| 纯文本转段落导致全文抖动流变化 | 低（但用户会感知） | 只在"含公式 && `math_enabled`"时切换；CHANGELOG 说明（§5.6 第 10 点） |
| RaTeX 上游 API 变动 | 低 | 锁定 0.1.16；只依赖 4 个公开入口（`parse` / `layout` / `validate_layout` / `to_display_list`）加字体度量；`em_px` 归一化有单测钉死（R5） |
| 预览降采样后细笔画断线 | 中 | 线宽下限 1.6 px、阈值 0.35；端到端第 4 步专门看预览 |
| exe 增大约 1.6 MB | 低 | 可接受；不启用 mhchem |
| 富文本 run 边界切开公式 | 低 | 规定公式须在同一 run 内，文档说明 |
| 大量公式重复排版拖慢渲染 | 低 | 单条不到 1 ms；必要时在 `MathCtx` 内按（源码、样式、可用宽度）做页内缓存 |
| 公式内中文回退度量不精确 | 低 | 只影响宽度估计；方案已验证 |

## 9. 待确认项（都已给默认值，不确认也能开工）

| # | 事项 | 默认 | 说明 |
|---|---|---|---|
| D1 | 是否内置 KaTeX 字体做兜底 | **内置（需负责人签字）** | "括号不是手写的"已由 T2 手绘解决；内置字体只在 `∂ ⋯ ∘ ℝ` 这类罕见符号上出现，实测 20 个 TTF 共 501.6 KB。**但内嵌等于修改 README"仓库与发布包不包含任何字体文件"这条承诺**（见 §5.10），这一条必须由项目负责人明确点头，实施者不得自行决定。不内置的后果：这些符号缺失，T3 整层退化为"缺字跳过" |
| D2 | mhchem（`\ce` 化学式） | 不启用 | 需要时开一个 feature 即可 |
| D3 | 同一公式内普通括号是否也改手绘 | 有伸缩括号时改 | 避免一半手绘、一半字体；判定落点是 `FormulaPlan.stretchy_delim`（§5.4） |
| D4 | 正文缺字画豆腐块的存量问题 | 另开 issue | 修它会改变现有输出，不混进本期 |
| D5 | Word 公式编辑器（OMML）识别 | 另开 issue | 与本需求是两件事 |
| D6 | Python 版同步 | 暂不做 | README 承诺两版同步，公式先在 Rust 版落地 |
| D7 | 公式识别是否默认开启 | `math_enabled = true` | 关掉后 `$` 按普通字符。默认开是为了开箱即用；存量文档里成对 `$` 会因此变样，CHANGELOG 要写明并提供开关 |
| D8 | 接受"含公式的段落走新排版路径、不含公式逐字节不变"这个边界 | 接受 | 这是零回归与工期之间的取舍：把新路径做成唯一实现能省 1 天，但会让存量文档的上标/重音符行位移，不值得 |

## 附录 A：DisplayList 项 → 处理方式对照（实测，RaTeX 0.1.16）

DisplayList 的坐标是 em 单位、y 向下、原点在左上、基线在 `y = height`。

**读法（R9）**：表里没标样式的行，尺寸会随数学样式变化——`\left( \frac{a}{b} \right)` 在 **Text** 样式用的是 `Size1-Regular`（宽 0.458、整式 1.527×0.850×0.350），**Display** 才是表里写的 `Size2-Regular`；`\binom{n}{k}` 同理（Text → `Size1-Regular`）。写单测断言尺寸时**必须带样式**，照抄表格会直接失败。

| LaTeX | DisplayList 里的形态 | 处理 |
|---|---|---|
| 分数线 `\frac`、`\overline` | `Line`，厚 0.04 em | 手绘横线 |
| `\sqrt`（矮被开方数） | 字形 `√` U+221A，`Main-Regular`（宽 0.833、高 0.800、深 0.200）+ `Line` 上横线 | 手绘根号 + 横线 |
| `\sqrt`（高被开方数） | 字形 `√` U+221A，`Size3-Regular`（宽 1.0、高 1.45、深 0.95）+ `Line` | 同上 |
| `\left( \frac{a}{b} \right)` | 字形，`Size2-Regular`（宽 0.597、高 1.150、深 0.650） | 手绘，按预留框伸缩 |
| `\bigl(` | 字形，`Size1-Regular`（宽 0.458、高 0.85、深 0.35） | 手绘 |
| `\binom` 的括号 | 字形，`Size3-Regular`（宽 0.736、高 1.45、深 0.95） | 手绘 |
| `\begin{cases}` 的大括号 | 字形，`Size4-Regular`（宽 0.806、高 1.750、深 1.250） | 手绘 |
| 普通尺寸的 `[ ] { }`、`\|`、`⟨ ⟩`、`⌊ ⌋` | 字形，`Main-Regular`（`[` 宽 0.278、`{` 宽 0.5；U+2223、U+27E8/9、U+230A/B） | 手写字体有就用字体；公式里有伸缩括号时（D3）或手写字体缺字时手绘 |
| `\sum` `\prod` `\int` `\oint` `\bigcup` | 字形，`Size2-Regular`：∑ U+2211（宽 1.444、高 1.05、深 0.55）、∏ U+220F（宽 1.278）、∫ U+222B（宽 0.556、高 1.36、深 0.862）、∮ U+222E、⋃ U+22C3（宽 1.111） | 手绘 |
| `\vec` | 填充 `Path`，24 条命令，高约 0.20 em | 手绘短箭头 |
| `\overrightarrow` / `\overleftrightarrow` | 填充 `Path`，327 / 673 条命令，高约 0.52 em | 手绘长箭头 / 双向箭头 |
| `\widehat` / `\widetilde` | 填充 `Path`，14 / 18 条命令，高约 0.22 em | 手绘帽子 / 波浪 |
| `\overbrace` / `\underbrace` | 填充 `Path`，约 440 条命令，高约 0.55 em | 手绘横向大括号 |
| `\bar` `\hat` `\tilde` `\dot` `\ddot` | 普通字形：U+02C9、U+005E、U+007E、U+02D9、U+00A8（`Main-Regular`） | 手绘小重音 |
| `\boxed` | 4 条细 `Rect` | 手绘方框 |
| `x'` 的撇 | 字形 U+2032，`scale` = 0.7 | 手写字体（缺字则替换成 `'`） |
| `! ' ( ) + , - = ± Δ`、希腊字母、`→ ∠ ∥ ≤` | 字形，`Main-Regular` 或 `Math-Italic` | 试验里楷体和 Segoe Print 都能直接画出，由手写字体接管 |
| 普通字母、数字、`+ = ≤ → α β` | 普通字形，各种字体 | T1；缺字 → T3 |
| `\text{}` 里的汉字 | 字形，字体名 `CJK-Regular`（KaTeX 字体里并没有这些字） | **只能是 T1**：取手写字体 |
| `\mathbb{R}` `\mathcal{N}`、`∂ ⋯ ∘` | `AMS-Regular` 等字体字形 | T1；缺字 → T3 |

**字形的三层判定规则**（按顺序）：

1. 字体名是 `Size1-Regular` ~ `Size4-Regular` → 结构件（T2）；
2. 字符是 `√` U+221A → 结构件；
3. 字符是窄重音（U+02C9、U+005E、U+007E、U+02D9、U+00A8、U+00AF、U+20D7、U+20DB 等）→ 结构件；
4. 字符是定界符（`( ) [ ]`、U+2223、U+2225、U+27E8/9、U+230A/B、U+2308/9）→ **`FormulaPlan.stretchy_delim` 为 `true` 或手写字体缺字时 → 结构件（T2）**，否则走 T1。注意"本式有没有伸缩括号"是**公式级**信息，只能在规划阶段算（§5.4 第 8 步），不能在 draw 里逐字形判；
5. 字体名是 `CJK-Regular` → 手写字体（T1），不走 T3；
6. 其余：手写字体有这个字 → T1；没有 → T3。

试验里 20 条公式实际用到的字体：`AMS-Regular`、`CJK-Regular`、`Caligraphic-Regular`、`Main-Regular`、`Math-Italic`、`Size1`~`Size4-Regular`。

## 附录 B：试验样张

每张对比图三排：**C** 字母用手写字体、结构件取 KaTeX 字形；**E** Segoe Print + 手绘笔画；**F** 楷体 + 手绘笔画。

| 图 | 内容 |
|---|---|
| [方程组](../../screenshots/issue10-formula-compare-cases.png) | 大括号：C 排显得生硬、和两行内容不配套；E / F 排才是手写的样子 |
| [求根公式](../../screenshots/issue10-formula-compare-quadratic.png) | 根号 + 上横线 + 分数线 |
| [求和](../../screenshots/issue10-formula-compare-sum.png) | ∑ 与上下限 |
| [向量](../../screenshots/issue10-formula-compare-vec.png) | 向量箭头 |
| [整页 20 条公式](../../screenshots/issue10-formula-sheet-poc.png) | E 方案全览：矩阵括号、二项式、方程组、积分、根式、箭头、上下横线全部是手绘；仍取自 KaTeX 字体的只有 `∘`、`⋯` 和花体 `𝒩` |

说明：试验里 ∑ ∫ 和圆括号是用折线近似画的，所以样张上略有棱角；正式实现走圆滑曲线（§5.5 末尾）。

**提交前注意**：这 5 张图目前是**未跟踪文件**（`git status` 显示 `?? docs/screenshots/issue10-formula-*.png`），评审通过后要和本文一起 `git add`，否则文档里的相对链接在别人机器上是死链。

## 附录 C：关键算法

### C.1 折行

```
输入：parse 得到的顶层节点序列 nodes，可用宽度 avail（em）

① 找断点。对 i in 1..nodes.len()：
     nodes[i] 是 Atom { family: Rel, .. }            → i 是断点（关系符前）
     nodes[i] 是 Atom { family: Bin, .. } 且前一个节点是"操作数" → i 是断点（二元运算符前）
   "前一个节点是操作数" = 类别为普通量 / 右定界符 / 内部结构（Ord / Close / Inner）。
   行首、或前面是运算符 / 关系符 / 左定界符 / 函数名 / 标点时，Bin 是一元负号，不断。
   前一个节点不是 Atom 时类别这样取：上下标节点取 base 的类别；\left…\right 取 Close；
   函数名（\sin 等）取 Op；其余取 Ord。

② 切段。按断点把 nodes 切成不可再分的段 s_1, s_2, …（每段连同它开头的运算符）。
   每段的宽度 = ratex_layout::layout(&段, &options).width

③ 装行。首行从 s_1 起逐段往后装，装到"再装下一段就超过 avail"为止。
   然后定对齐列（续行的 x 起点）：
     首行里有顶层关系符 → 取第一个关系符的右端（续行的运算符正好落在关系符后面，见 §2.3 的图）；
     首行没有关系符     → 取首行第一个断点之前那一段的宽度；
     两种情况都封顶 40% avail，防止关系符太靠右导致续行没地方放。
   后续各行可用宽度 = avail − 对齐列，同样贪心地装。
   单段本身超宽的，独占一行，交给第 ④ 步缩小。

④ 每一行单独 layout 成一个 DisplayList；第 k ≥ 1 行整体右移"对齐列"，这个宽度计入公式总宽。

⑤ 缩小：若最宽一行 > avail → scale = clamp(avail / 最宽行, 0.6, 1.0)。
```

`ParseNode::Atom { family: AtomFamily }` 与 `AtomFamily { Bin, Close, Inner, Open, Punct, Rel }` 都是公开类型（`ratex_parser::parse_node`）。注意 `\left( … \right)` 在 AST 里是单个节点，所以包在一对括号里的式子不会被从中间断开。

### C.2 Path 分类

RaTeX 对箭头 / 帽子 / 大括号输出的是没有标签的填充路径。按"沿 x 方向分 5 段，量每段的上下轮廓"分类，试验中 7 类全部分对：

```
把路径所有命令的控制点按 x 分到 5 个等宽桶；每桶记 top[i]（最小 y）、bot[i]（最大 y）、空桶标记
thick[i] = bot[i] − top[i]；hgt = 全体最大 y − 最小 y

① 两端厚度差大：|thick[4] − thick[0]| ≥ 0.4 × hgt            → 箭头
② 两端厚、中间细（两端 thick ≥ 0.5 × hgt，第 1、3 桶 ≤ 0.45 × hgt）：
      第 2 桶为空或 thick[2] ≤ 0.25 × hgt                      → 双向箭头
      第 1、3 桶的上沿（或下沿）相差超过 0.25 × hgt             → 波浪
      否则                                                     → 大括号（尖朝上还是朝下看路径在基线的哪一侧）
③ 左右对称：
      中间上沿比两侧高出 0.2 × hgt 以上                         → 帽子
      中间上沿比两侧低 0.2 × hgt 以上                           → 波浪
④ 其余                                                        → 认不出，按 KaTeX 路径原样填充
```

空桶要显式处理（试验里第一版把空桶当成最小值，把上下大括号误判成帽子）；大括号的朝向要用"相对基线"的坐标判断，不能用画布绝对坐标。

### C.3 试验里的标准公式与尺寸（写单测用）

| 公式 | Display 样式尺寸（宽 / 高 / 深，em） |
|---|---|
| 求根公式 `x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}` | 8.92 / 1.59 / 0.69 |
| 求和 `\sum_{i=1}^{n} i = \frac{n(n+1)}{2}` | 7.23 / 1.73 / 1.36 |
| 矩阵 `\begin{pmatrix} a & b \\ c & d \end{pmatrix}` | 3.52 / 1.45 / 0.95 |

这些数值绑定 RaTeX 0.1.16；升级版本时允许变化，但必须是有意的。

## 附录 D：手写字体 vs KaTeX 的 advance 实测（R1 的依据）

量法：`FontFace::glyph_width(ch, 100.0) / 100`（即"这个字在 1 em 下占多少 em"）。KaTeX 一列取自 `ratex_font::get_char_metrics`，手写字体一列是系统实装字体。**换字体、换字号策略都要重跑这张表**。

| 字符 | KaTeX 预留 | 楷体 simkai | 宋体 simsun | 微软雅黑 msyh | Segoe Print |
|---|---|---|---|---|---|
| `a` | 0.529 | 0.50 | 0.50 | 0.55 | 0.59 |
| `b` | 0.429 | 0.50 | 0.50 | 0.64 | 0.58 |
| `x` | 0.572 | 0.50 | 0.50 | 0.51 | 0.54 |
| `n` | 0.600 | 0.50 | 0.50 | 0.62 | 0.66 |
| `2` | 0.500 | 0.50 | 0.50 | 0.59 | **0.73** |
| `0` | 0.500 | 0.50 | 0.50 | 0.59 | **0.73** |
| `+` | 0.778 | 0.50 | 0.50 | 0.74 | 0.57 |
| `=` | 0.778 | 0.50 | 0.50 | 0.74 | 0.63 |
| `−` U+2212 | 0.778 | **1.00** | **1.00** | 0.74 | 0.58 |
| `(` | 0.389 | 0.50 | 0.50 | 0.33 | 0.40 |

读法：

- 中文手写字体（楷体 / 宋体这一类）把 ASCII 全做成 **0.5 em 等宽**，所以 `+ = −` 偏窄、`−` 偏宽（1 em 全角，超出 0.22 em）；`(` 略宽。
- 西文手写体（Segoe Print）的**数字**普遍比 KaTeX 宽 40% 以上，`b^2`、`4ac`、`2a` 会直接叠字。
- 结论：这不是"某款字体的问题"，而是**必然存在**的差异 → 必须按 §5.4.1 统一做居中 + 超宽缩字号，不能指望"用户选个好字体就好了"。
- 反例（不需要适配的）：`\text{}` 里的汉字两边都是 1 em；`√ ∑ ∫` 走 T2 手绘。
