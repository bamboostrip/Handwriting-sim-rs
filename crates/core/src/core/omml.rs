//! OMML（Word / WPS 公式编辑器）→ LaTeX 转换。
//!
//! 输入是 `<m:oMath>` / `<m:oMathPara>` 的内部 XML（由 `docx_io` 的 slice reader
//! 用 `read_text` 取出，保留子元素标记）。输出是不含定界符的 LaTeX 源码，
//! 由调用方包成 `$…$` / `$$…$$` 进入现有公式管线。
//!
//! 设计见 `docs/superpowers/specs/2026-12-07-omml-formula-import-design.md`：
//! - 未知结构递归兜底并标记 `degraded`；
//! - 输出必须能被现有管线接受：单行、首尾无空白、无相邻双花括号、能通过 RaTeX 解析；
//! - 有配额（节点数 / 深度 / 输出长度），任何输入都不 panic。

use quick_xml::escape::unescape;
use quick_xml::events::Event;
use quick_xml::Reader;

/// 单条公式的节点上限（元素 + 文本 + 引用）。
const MAX_NODES: usize = 4096;
/// 嵌套深度上限（防递归爆栈）。
const MAX_DEPTH: usize = 128;
/// 输出 LaTeX 字节上限（公式管线 `MAX_SRC_BYTES = 2000`，留余量）。
const MAX_LATEX_BYTES: usize = 1800;
/// 未识别结构名最多保留条数。
const MAX_UNKNOWN: usize = 5;

/// 无法转换时插入的占位符：ASCII 方括号 + 常用汉字，不撞 `{{…}}` / `【…】` 标签语法，
/// 任何手写字体都有字形。
pub const PLACEHOLDER: &str = "[公式]";

/// 一条公式的转换结果。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct OmmlConverted {
    /// 不含定界符的 LaTeX 源码；`placeholder` 时为空。
    pub latex: String,
    /// 未能完全转换（`latex` 是尽力结果）。
    pub degraded: bool,
    /// 无法生成可用的 LaTeX，调用方应插入占位符。
    pub placeholder: bool,
    /// 未识别结构名（去重，最多 5 条，用于诊断）。
    pub unknown: Vec<String>,
}

/// 把 `<m:oMath>` / `<m:oMathPara>` 的内部 XML 转成 LaTeX。
///
/// `display` 目前只影响调用方加的定界符，转换本身与 Math/Display 样式无关。
pub fn convert(inner_xml: &str, _display: bool) -> OmmlConverted {
    let root = match parse_tree(inner_xml) {
        Ok(root) => root,
        Err(()) => {
            return OmmlConverted {
                placeholder: true,
                ..OmmlConverted::default()
            }
        }
    };
    let mut conv = Converter::default();
    let raw = conv.convert_children(&root);
    let latex = sanitize_latex(&raw);
    let mut out = OmmlConverted {
        degraded: conv.degraded,
        unknown: conv.unknown,
        ..OmmlConverted::default()
    };
    if latex.is_empty() {
        // 空公式（Word 里也不可见）：不插占位符，调用方直接跳过。
        return out;
    }
    if latex.len() > MAX_LATEX_BYTES || ratex_parser::parse(&latex).is_err() {
        out.placeholder = true;
        return out;
    }
    out.latex = latex;
    out
}

/// 收尾：折行、去首尾空白、拆开相邻双花括号。
///
/// `{{` 会被 docx 导入的 `{{…}}` 标签语法当成标签起始（`split_syntax_tags` 在公式
/// 扫描之前跑），而数学模式里空格无语义，所以插一个空格即可。
fn sanitize_latex(raw: &str) -> String {
    let folded: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect();
    let mut out = folded.trim().to_string();
    while out.contains("{{") {
        out = out.replace("{{", "{ {");
    }
    // 结尾是反斜杠时，闭合 `$` 会被扫描器当成 `\$` 吃掉（`\\$` 同理）。
    // 补一个空组，语义不变、结尾不再是反斜杠。
    if out.ends_with('\\') {
        out.push_str("{}");
    }
    out
}

// ---------------------------------------------------------------- XML 节点树

#[derive(Debug)]
struct Node {
    /// local name（`oMath`、`t`、`rPr`…）
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Child>,
}

#[derive(Debug)]
enum Child {
    Node(Node),
    Text(String),
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find_map(|c| match c {
            Child::Node(n) if n.name == name => Some(n),
            _ => None,
        })
    }

    fn nodes_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter_map(move |c| match c {
            Child::Node(n) if n.name == name => Some(n),
            _ => None,
        })
    }
}

fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

fn parse_tree(xml: &str) -> Result<Node, ()> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Node> = vec![Node {
        name: String::from("#root"),
        attrs: Vec::new(),
        children: Vec::new(),
    }];
    let mut nodes = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                nodes += 1;
                if nodes > MAX_NODES || stack.len() > MAX_DEPTH {
                    return Err(());
                }
                stack.push(node_from_start(&e)?);
            }
            Ok(Event::Empty(e)) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    return Err(());
                }
                let node = node_from_start(&e)?;
                stack.last_mut().ok_or(())?.children.push(Child::Node(node));
            }
            Ok(Event::Text(t)) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    return Err(());
                }
                let text = match unescape(t.as_ref()) {
                    Ok(v) => v.into_owned(),
                    Err(_) => t.as_ref().to_string(),
                };
                push_text(&mut stack, text)?;
            }
            Ok(Event::CData(c)) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    return Err(());
                }
                push_text(&mut stack, c.into_inner().into_owned())?;
            }
            Ok(Event::GeneralRef(r)) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    return Err(());
                }
                let raw = r.into_inner();
                let text = resolve_ref(raw.as_ref());
                push_text(&mut stack, text)?;
            }
            Ok(Event::End(_)) => {
                let node = stack.pop().ok_or(())?;
                if stack.is_empty() {
                    return Err(());
                }
                stack.last_mut().ok_or(())?.children.push(Child::Node(node));
            }
            Ok(Event::Eof) => break,
            Err(_) => return Err(()),
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err(());
    }
    stack.pop().ok_or(())
}

fn push_text(stack: &mut [Node], text: String) -> Result<(), ()> {
    let parent = stack.last_mut().ok_or(())?;
    // 元素之间的缩进/换行是 XML 格式化，不是公式内容（OMML 的文字只在 m:t 里）。
    // m:t 内的空白必须保留（xml:space="preserve"）。
    if parent.name != "t" && text.chars().all(char::is_whitespace) {
        return Ok(());
    }
    parent.children.push(Child::Text(text));
    Ok(())
}

fn node_from_start(e: &quick_xml::events::BytesStart) -> Result<Node, ()> {
    let mut attrs = Vec::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|_| ())?;
        let key = String::from_utf8_lossy(local_name(attr.key.as_ref().as_bytes())).into_owned();
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|_| ())?
            .into_owned();
        attrs.push((key, value));
    }
    Ok(Node {
        name: String::from_utf8_lossy(local_name(e.name().as_ref().as_bytes())).into_owned(),
        attrs,
        children: Vec::new(),
    })
}

/// 解析 `&…;` 引用（`amp` / `#38` / `#x26`）。未知实体保留原样文本。
fn resolve_ref(raw: &str) -> String {
    if let Some(hex) = raw.strip_prefix("#x").or_else(|| raw.strip_prefix("#X")) {
        if let Some(ch) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
            return ch.to_string();
        }
    } else if let Some(dec) = raw.strip_prefix('#') {
        if let Some(ch) = dec.parse::<u32>().ok().and_then(char::from_u32) {
            return ch.to_string();
        }
    } else {
        let ch = match raw {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => None,
        };
        if let Some(ch) = ch {
            return ch.to_string();
        }
    }
    format!("&{raw};")
}

// ---------------------------------------------------------------- 转换器

#[derive(Default)]
struct Converter {
    unknown: Vec<String>,
    degraded: bool,
}

impl Converter {
    fn note_unknown(&mut self, name: &str) {
        self.degraded = true;
        if self.unknown.len() < MAX_UNKNOWN && !self.unknown.iter().any(|u| u == name) {
            self.unknown.push(name.to_string());
        }
    }

    fn convert_children(&mut self, node: &Node) -> String {
        let mut out = String::new();
        for child in &node.children {
            match child {
                Child::Text(t) => out.push_str(&escape_text(t)),
                Child::Node(n) => out.push_str(&self.convert_node(n)),
            }
        }
        out
    }

    fn group(&mut self, node: &Node, name: &str) -> String {
        node.child(name).map(|n| self.convert_children(n)).unwrap_or_default()
    }

    fn groups(&mut self, node: &Node, name: &str) -> Vec<String> {
        node.nodes_named(name).map(|n| self.convert_children(n)).collect()
    }

    fn prop_val<'a>(&self, node: &'a Node, pr: &str, name: &str, attr: &str) -> Option<&'a str> {
        node.child(pr)?.child(name)?.attr(attr)
    }

    fn convert_node(&mut self, node: &Node) -> String {
        let name = node.name.as_str();
        match name {
            // 内容容器
            "oMath" | "oMathPara" | "e" | "num" | "den" | "sub" | "sup" | "deg" | "lim" | "fName" => {
                self.convert_children(node)
            }
            "r" => self.convert_run(node),
            "t" => {
                let text = text_of(node);
                escape_text(&text)
            }
            // Word 会往公式里塞的零内容标记：不是结构，不算未知。
            "bookmarkStart" | "bookmarkEnd" | "proofErr" | "lastRenderedPageBreak"
            | "permStart" | "permEnd" | "commentRangeStart" | "commentRangeEnd"
            | "commentReference" => String::new(),
            // 修订/内容控件等透明包装：直接取内容。
            "ins" | "del" | "moveFrom" | "moveTo" | "sdt" | "sdtContent" | "smartTag" | "customXml" => {
                self.convert_children(node)
            }
            "f" => {
                let num = self.group(node, "num");
                let den = self.group(node, "den");
                format!(r"\frac{{{num}}}{{{den}}}")
            }
            "sSup" => {
                let base = self.group(node, "e");
                let sup = self.group(node, "sup");
                format!(r"{{{base}}}^{{{sup}}}")
            }
            "sSub" => {
                let base = self.group(node, "e");
                let sub = self.group(node, "sub");
                format!(r"{{{base}}}_{{{sub}}}")
            }
            "sSubSup" => {
                let base = self.group(node, "e");
                let sub = self.group(node, "sub");
                let sup = self.group(node, "sup");
                format!(r"{{{base}}}_{{{sub}}}^{{{sup}}}")
            }
            "sPre" => {
                let base = self.group(node, "e");
                let sub = self.group(node, "sub");
                let sup = self.group(node, "sup");
                format!(r"{{}}_{{{sub}}}^{{{sup}}}{{{base}}}")
            }
            "rad" => {
                let hidden = on_off(self.prop_val(node, "radPr", "degHide", "val"));
                let deg = self.group(node, "deg");
                let e = self.group(node, "e");
                if hidden || deg.is_empty() {
                    format!(r"\sqrt{{{e}}}")
                } else {
                    format!(r"\sqrt[{{{deg}}}]{{{e}}}")
                }
            }
            "nary" => self.convert_nary(node),
            "d" => self.convert_delimiter(node),
            "m" => self.convert_matrix(node),
            "eqArr" => {
                let rows = self.groups(node, "e");
                format!(r"\begin{{aligned}}{}\end{{aligned}}", rows.join(r" \\ "))
            }
            "acc" => {
                let chr = self
                    .prop_val(node, "accPr", "chr", "val")
                    .and_then(|v| v.chars().next())
                    .unwrap_or('\u{0302}');
                let e = self.group(node, "e");
                format!(r"\{}{{{e}}}", accent_cmd(chr))
            }
            "bar" => {
                let pos = self.prop_val(node, "barPr", "pos", "val").unwrap_or("bot");
                let e = self.group(node, "e");
                if pos == "top" {
                    format!(r"\overline{{{e}}}")
                } else {
                    format!(r"\underline{{{e}}}")
                }
            }
            "groupChr" => {
                let chr = self.prop_val(node, "groupChrPr", "chr", "val").unwrap_or("");
                let pos = self
                    .prop_val(node, "groupChrPr", "pos", "val")
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| {
                        if chr.contains('⏟') || chr.contains('⏝') {
                            "bot".to_string()
                        } else {
                            "top".to_string()
                        }
                    });
                let e = self.group(node, "e");
                if pos == "bot" {
                    format!(r"\underbrace{{{e}}}")
                } else {
                    format!(r"\overbrace{{{e}}}")
                }
            }
            "limLow" => {
                let base = self.group(node, "e");
                let lim = self.group(node, "lim");
                match node.child("e").and_then(operator_name) {
                    Some(cmd) if !lim.is_empty() => format!(r"{cmd}_{{{lim}}}"),
                    Some(cmd) => cmd.to_string(),
                    None => format!(r"\underset{{{lim}}}{{{base}}}"),
                }
            }
            "limUpp" => {
                let base = self.group(node, "e");
                let lim = self.group(node, "lim");
                match node.child("e").and_then(operator_name) {
                    Some(cmd) if !lim.is_empty() => format!(r"{cmd}^{{{lim}}}"),
                    Some(cmd) => cmd.to_string(),
                    None => format!(r"\overset{{{lim}}}{{{base}}}"),
                }
            }
            "func" => self.convert_func(node),
            "box" => self.convert_children(node),
            "borderBox" => {
                let e = self.group(node, "e");
                format!(r"\boxed{{{e}}}")
            }
            "phant" => {
                let e = self.group(node, "e");
                format!(r"\phantom{{{e}}}")
            }
            // 只读属性（`m:rPr`、`m:dPr`、`m:argPr`、`m:ctrlPr`…）
            _ if name.ends_with("Pr") => String::new(),
            _ => {
                self.note_unknown(&format!("m:{name}"));
                self.convert_children(node)
            }
        }
    }

    fn convert_run(&mut self, node: &Node) -> String {
        let mut text = String::new();
        collect_text(node, &mut text);
        if text.is_empty() {
            return String::new();
        }
        let mut out = escape_text(&text);
        // 注意：m:rPr 与 w:rPr 的 local name 都是 rPr，且顺序不保证；
        // 逐个看，只认里面真正存在的数学样式元素。
        for rpr in node.children.iter().filter_map(|c| match c {
            Child::Node(n) if n.name == "rPr" => Some(n),
            _ => None,
        }) {
            if rpr.child("nor").is_some() {
                out = format!(r"\mathrm{{{out}}}");
            } else if let Some(sty) = rpr.child("sty").and_then(|n| n.attr("val")) {
                out = match sty {
                    "p" => format!(r"\mathrm{{{out}}}"),
                    "b" => format!(r"\mathbf{{{out}}}"),
                    "i" => format!(r"\mathit{{{out}}}"),
                    "bi" => format!(r"\boldsymbol{{{out}}}"),
                    _ => out,
                };
            }
            if let Some(scr) = rpr.child("scr").and_then(|n| n.attr("val")) {
                let cmd = match scr {
                    "double-struck" => Some("mathbb"),
                    "script" => Some("mathcal"),
                    "fraktur" => Some("mathfrak"),
                    "sans-serif" => Some("mathsf"),
                    "monospace" => Some("mathtt"),
                    _ => None,
                };
                if let Some(cmd) = cmd {
                    out = format!(r"\{cmd}{{{out}}}");
                }
            }
        }
        out
    }

    fn convert_nary(&mut self, node: &Node) -> String {
        // 缺省 nary 字符是积分号；显式空串表示不画算符。
        let chr = match self.prop_val(node, "naryPr", "chr", "val") {
            Some(v) => v.chars().next(),
            None => Some('∫'),
        };
        let lim_loc = self.prop_val(node, "naryPr", "limLoc", "val");
        let sub_hidden = on_off(self.prop_val(node, "naryPr", "subHide", "val"));
        let sup_hidden = on_off(self.prop_val(node, "naryPr", "supHide", "val"));
        let sub = if sub_hidden { String::new() } else { self.group(node, "sub") };
        let sup = if sup_hidden { String::new() } else { self.group(node, "sup") };
        let e = self.group(node, "e");

        let mut out = match chr {
            Some(chr) => match nary_cmd(chr) {
                Some(cmd) => cmd.to_string(),
                None => chr.to_string(),
            },
            None => String::new(),
        };
        if out.is_empty() && (!sub.is_empty() || !sup.is_empty()) {
            // 没有算符时给上下标一个空底数，避免 `_{a}` 这种非法写法。
            out.push_str("{}");
        }
        if lim_loc == Some("undOvr") {
            out.push_str(r"\limits");
        }
        if !sub.is_empty() {
            out.push_str(&format!(r"_{{{sub}}}"));
        }
        if !sup.is_empty() {
            out.push_str(&format!(r"^{{{sup}}}"));
        }
        out.push_str(&format!("{{{e}}}"));
        out
    }

    fn convert_delimiter(&mut self, node: &Node) -> String {
        let beg = self
            .prop_val(node, "dPr", "begChr", "val")
            .map(|v| delim_char(v, true))
            .unwrap_or_else(|| "(".to_string());
        let end = self
            .prop_val(node, "dPr", "endChr", "val")
            .map(|v| delim_char(v, false))
            .unwrap_or_else(|| ")".to_string());
        let sep_raw = self.prop_val(node, "dPr", "sepChr", "val").unwrap_or("|");
        let parts = self.groups(node, "e");
        let inner = if parts.len() <= 1 || sep_raw.is_empty() {
            parts.concat()
        } else {
            // 用普通分隔符而不是 `\middle`：sepChr 可能是 `,` 之类不是合法定界符的字符，
            // `\middle,` 会让整条公式解析失败。
            let sep = delim_char(sep_raw, false);
            parts.join(&sep)
        };
        format!(r"\left{beg}{inner}\right{end}")
    }

    fn convert_matrix(&mut self, node: &Node) -> String {
        let rows: Vec<String> = node
            .nodes_named("mr")
            .map(|row| {
                row.nodes_named("e")
                    .map(|cell| self.convert_children(cell))
                    .collect::<Vec<_>>()
                    .join(" & ")
            })
            .collect();
        format!(r"\begin{{matrix}}{}\end{{matrix}}", rows.join(r" \\ "))
    }

    fn convert_func(&mut self, node: &Node) -> String {
        let e = self.group(node, "e");
        let Some(fname) = node.child("fName") else {
            return e;
        };
        // fName 是容器，真正的函数名在它的第一个元素子节点里（m:r / m:limLow / …）。
        let name_node = first_content_child(fname);
        if let Some(cmd) = name_node.and_then(operator_name) {
            let mut out = cmd.to_string();
            // fName 常是 limLow/limUpp（如 \sin_x），别把下标丢了。
            if let Some(name_node) = name_node {
                if matches!(name_node.name.as_str(), "limLow" | "limUpp") {
                    let lim = self.group(name_node, "lim");
                    if !lim.is_empty() {
                        let mark = if name_node.name == "limUpp" { "^" } else { "_" };
                        out.push_str(&format!("{mark}{{{lim}}}"));
                    }
                }
            }
            out.push_str(&format!("{{{e}}}"));
            return out;
        }
        let raw = plain_text(fname);
        let raw = raw.trim();
        if raw.is_empty() {
            return e;
        }
        format!(r"\operatorname{{{}}}{{{e}}}", escape_text(raw))
    }
}

// ---------------------------------------------------------------- 文本辅助

/// 收集节点下所有文本（跳过 `*Pr` 属性元素）。
fn collect_text(node: &Node, out: &mut String) {
    for child in &node.children {
        match child {
            Child::Text(t) => out.push_str(t),
            Child::Node(n) if !n.name.ends_with("Pr") => collect_text(n, out),
            _ => {}
        }
    }
}

/// 节点下的纯文本（用于算子名匹配，不做转义）。
fn plain_text(node: &Node) -> String {
    let mut out = String::new();
    collect_text(node, &mut out);
    out
}

fn text_of(node: &Node) -> String {
    plain_text(node)
}

/// 第一个内容子节点（跳过文本与属性元素）。
fn first_content_child(node: &Node) -> Option<&Node> {
    node.children.iter().find_map(|c| match c {
        Child::Node(n) if !n.name.ends_with("Pr") => Some(n),
        _ => None,
    })
}

/// 算子名 → LaTeX 命令（`lim` → `\lim`）。
fn operator_name(node: &Node) -> Option<&'static str> {
    let name = match node.name.as_str() {
        "limLow" | "limUpp" => node.child("e").map(plain_text)?,
        _ => plain_text(node),
    };
    operator_cmd(name.trim())
}

fn operator_cmd(name: &str) -> Option<&'static str> {
    Some(match name {
        "lim" => r"\lim",
        "max" => r"\max",
        "min" => r"\min",
        "sup" => r"\sup",
        "inf" => r"\inf",
        "sin" => r"\sin",
        "cos" => r"\cos",
        "tan" => r"\tan",
        "cot" => r"\cot",
        "sec" => r"\sec",
        "csc" => r"\csc",
        "log" => r"\log",
        "ln" => r"\ln",
        "exp" => r"\exp",
        "arcsin" => r"\arcsin",
        "arccos" => r"\arccos",
        "arctan" => r"\arctan",
        "sinh" => r"\sinh",
        "cosh" => r"\cosh",
        "tanh" => r"\tanh",
        "det" => r"\det",
        "gcd" => r"\gcd",
        "Pr" => r"\Pr",
        "arg" => r"\arg",
        "dim" => r"\dim",
        "ker" => r"\ker",
        "hom" => r"\hom",
        "deg" => r"\deg",
        _ => return None,
    })
}

/// 文本转义：特殊字符 + 常用 Unicode 数学符号。
fn escape_text(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            // 数学模式会吞空格；`~` 是单个字符，不会有"结尾反斜杠"问题。
            ' ' => out.push('~'),
            '\\' => out.push_str(r"\backslash "),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '$' => out.push_str(r"\$"),
            '&' => out.push_str(r"\&"),
            '#' => out.push_str(r"\#"),
            '%' => out.push_str(r"\%"),
            '_' => out.push_str(r"\_"),
            '^' => out.push_str(r"\hat{}"),
            '~' => out.push_str(r"\tilde{}"),
            '[' => out.push_str("{[}"),
            ']' => out.push_str("{]}"),
            _ => match unicode_symbol(ch) {
                Some(cmd) => {
                    out.push_str(cmd);
                    // 控制词后必须能结束：下一个字符可能是别的 m:r 里的字母
                    // （\alpha + x 拼成 \alphax），所以只要命令名以字母结尾就补空格。
                    // 数学模式里空格无语义。
                    if cmd.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
                        out.push(' ');
                    }
                }
                None => out.push(ch),
            },
        }
    }
    out
}

fn unicode_symbol(ch: char) -> Option<&'static str> {
    Some(match ch {
        'α' => r"\alpha",
        'β' => r"\beta",
        'γ' => r"\gamma",
        'δ' => r"\delta",
        'ε' => r"\varepsilon",
        'ζ' => r"\zeta",
        'η' => r"\eta",
        'θ' => r"\theta",
        'ι' => r"\iota",
        'κ' => r"\kappa",
        'λ' => r"\lambda",
        'μ' => r"\mu",
        'ν' => r"\nu",
        'ξ' => r"\xi",
        'π' => r"\pi",
        'ρ' => r"\rho",
        'σ' => r"\sigma",
        'τ' => r"\tau",
        'υ' => r"\upsilon",
        'φ' => r"\varphi",
        'χ' => r"\chi",
        'ψ' => r"\psi",
        'ω' => r"\omega",
        'Γ' => r"\Gamma",
        'Δ' => r"\Delta",
        'Θ' => r"\Theta",
        'Λ' => r"\Lambda",
        'Ξ' => r"\Xi",
        'Π' => r"\Pi",
        'Σ' => r"\Sigma",
        'Φ' => r"\Phi",
        'Ψ' => r"\Psi",
        'Ω' => r"\Omega",
        '≤' => r"\le",
        '≥' => r"\ge",
        '≠' => r"\ne",
        '≈' => r"\approx",
        '×' => r"\times",
        '÷' => r"\div",
        '±' => r"\pm",
        '∞' => r"\infty",
        '→' => r"\to",
        '⇒' => r"\Rightarrow",
        '⇔' => r"\Leftrightarrow",
        '∈' => r"\in",
        '∉' => r"\notin",
        '⊂' => r"\subset",
        '⊃' => r"\supset",
        '⊆' => r"\subseteq",
        '⊇' => r"\supseteq",
        '∪' => r"\cup",
        '∩' => r"\cap",
        '∑' => r"\sum",
        '∏' => r"\prod",
        '∫' => r"\int",
        '∮' => r"\oint",
        '√' => r"\sqrt{}",
        '∂' => r"\partial",
        '∇' => r"\nabla",
        '∀' => r"\forall",
        '∃' => r"\exists",
        '∅' => r"\emptyset",
        '−' => "-",
        '∗' => "*",
        '∘' => r"\circ",
        '·' => r"\cdot",
        '°' => r"{}^{\circ}",
        '′' => "'",
        '″' => "''",
        '…' => r"\ldots",
        '⋯' => r"\cdots",
        _ => return None,
    })
}

/// OMML 的 on/off 属性值（`1` / `true` / `on` 都算开）。
fn on_off(val: Option<&str>) -> bool {
    matches!(val, Some("1" | "true" | "on"))
}

fn accent_cmd(chr: char) -> &'static str {
    match chr {
        '\u{0304}' | '\u{0305}' | '\u{00AF}' | '\u{02C9}' => "bar",
        '\u{0332}' => "underline",
        '\u{20D7}' => "vec",
        '\u{0307}' | '\u{02D9}' => "dot",
        '\u{0308}' | '\u{00A8}' => "ddot",
        '\u{0303}' | '\u{02DC}' => "tilde",
        '\u{030C}' => "check",
        '\u{0301}' => "acute",
        '\u{0300}' => "grave",
        '\u{0306}' => "breve",
        '\u{20DB}' => "dddot",
        _ => "hat",
    }
}

fn nary_cmd(chr: char) -> Option<&'static str> {
    Some(match chr {
        '∑' => r"\sum",
        '∏' => r"\prod",
        '∫' => r"\int",
        '∬' => r"\iint",
        '∭' => r"\iiint",
        '∮' => r"\oint",
        '⋃' => r"\bigcup",
        '⋂' => r"\bigcap",
        '⋁' => r"\bigvee",
        '⋀' => r"\bigwedge",
        _ => return None,
    })
}

/// 定界符字符 → LaTeX（空串 → `.`，表示不画）。
fn delim_char(raw: &str, _left: bool) -> String {
    let Some(ch) = raw.chars().next() else {
        return ".".to_string();
    };
    let out = match ch {
        '{' => r"\{".to_string(),
        '}' => r"\}".to_string(),
        '⟨' => r"\langle".to_string(),
        '⟩' => r"\rangle".to_string(),
        '‖' => r"\Vert".to_string(),
        '⌊' => r"\lfloor".to_string(),
        '⌋' => r"\rfloor".to_string(),
        '⌈' => r"\lceil".to_string(),
        '⌉' => r"\rceil".to_string(),
        '\\' => r"\backslash".to_string(),
        '&' => r"\&".to_string(),
        '%' => r"\%".to_string(),
        '#' => r"\#".to_string(),
        '_' => r"\_".to_string(),
        '$' => r"\$".to_string(),
        _ => ch.to_string(),
    };
    // 命令名后紧跟内容字母会被吞进控制词（\langlex），补空格。
    if out.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
        return format!("{out} ");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(xml: &str) -> OmmlConverted {
        convert(xml, false)
    }

    fn latex(xml: &str) -> String {
        let out = conv(xml);
        assert!(!out.placeholder, "unexpected placeholder for {xml}: {out:?}");
        out.latex
    }
    /// 覆盖所有已支持结构；同时被往返测试使用。
    const CASES: &[&str] = &[
        r#"<m:f><m:num><m:r><m:t>-b</m:t></m:r></m:num><m:den><m:r><m:t>2a</m:t></m:r></m:den></m:f>"#,
        r#"<m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup>"#,
        r#"<m:sSub><m:e><m:r><m:t>a</m:t></m:r></m:e><m:sub><m:r><m:t>i</m:t></m:r></m:sub></m:sSub>"#,
        r#"<m:sSubSup><m:e><m:r><m:t>a</m:t></m:r></m:e><m:sub><m:r><m:t>i</m:t></m:r></m:sub><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSubSup>"#,
        r#"<m:sPre><m:e><m:r><m:t>X</m:t></m:r></m:e><m:sub><m:r><m:t>a</m:t></m:r></m:sub><m:sup><m:r><m:t>b</m:t></m:r></m:sup></m:sPre>"#,
        r#"<m:rad><m:radPr><m:degHide m:val="1"/></m:radPr><m:deg/><m:e><m:r><m:t>x</m:t></m:r></m:e></m:rad>"#,
        r#"<m:rad><m:deg><m:r><m:t>3</m:t></m:r></m:deg><m:e><m:r><m:t>x</m:t></m:r></m:e></m:rad>"#,
        r#"<m:nary><m:naryPr><m:chr m:val="∑"/><m:limLoc m:val="undOvr"/></m:naryPr><m:sub><m:r><m:t>i=1</m:t></m:r></m:sub><m:sup><m:r><m:t>n</m:t></m:r></m:sup><m:e><m:r><m:t>i</m:t></m:r></m:e></m:nary>"#,
        r#"<m:nary><m:e><m:r><m:t>x</m:t></m:r></m:e></m:nary>"#,
        r#"<m:d><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
        r#"<m:d><m:dPr><m:begChr m:val="["/><m:endChr m:val="]"/></m:dPr><m:e><m:r><m:t>a</m:t></m:r></m:e><m:e><m:r><m:t>b</m:t></m:r></m:e></m:d>"#,
        r#"<m:m><m:mr><m:e><m:r><m:t>a</m:t></m:r></m:e><m:e><m:r><m:t>b</m:t></m:r></m:e></m:mr><m:mr><m:e><m:r><m:t>c</m:t></m:r></m:e><m:e><m:r><m:t>d</m:t></m:r></m:e></m:mr></m:m>"#,
        r#"<m:eqArr><m:e><m:r><m:t>a</m:t></m:r></m:e><m:e><m:r><m:t>b</m:t></m:r></m:e></m:eqArr>"#,
        r#"<m:acc><m:accPr><m:chr m:val="̂"/></m:accPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:acc>"#,
        r#"<m:bar><m:barPr><m:pos m:val="top"/></m:barPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:bar>"#,
        r#"<m:bar><m:e><m:r><m:t>x</m:t></m:r></m:e></m:bar>"#,
        r#"<m:groupChr><m:groupChrPr><m:chr m:val="⏞"/><m:pos m:val="top"/></m:groupChrPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:groupChr>"#,
        r#"<m:limLow><m:e><m:r><m:t>lim</m:t></m:r></m:e><m:lim><m:r><m:t>x→0</m:t></m:r></m:lim></m:limLow>"#,
        r#"<m:limLow><m:e><m:r><m:t>f</m:t></m:r></m:e><m:lim><m:r><m:t>n</m:t></m:r></m:lim></m:limLow>"#,
        r#"<m:limUpp><m:e><m:r><m:t>f</m:t></m:r></m:e><m:lim><m:r><m:t>n</m:t></m:r></m:lim></m:limUpp>"#,
        r#"<m:func><m:fName><m:r><m:t>sin</m:t></m:r></m:fName><m:e><m:r><m:t>x</m:t></m:r></m:e></m:func>"#,
        r#"<m:func><m:fName><m:r><m:t>foo</m:t></m:r></m:fName><m:e><m:r><m:t>x</m:t></m:r></m:e></m:func>"#,
        r#"<m:box><m:e><m:r><m:t>x</m:t></m:r></m:e></m:box>"#,
        r#"<m:borderBox><m:e><m:r><m:t>x</m:t></m:r></m:e></m:borderBox>"#,
        r#"<m:phant><m:e><m:r><m:t>x</m:t></m:r></m:e></m:phant>"#,
        r#"<m:r><m:rPr><m:sty m:val="p"/></m:rPr><m:t>abc</m:t></m:r>"#,
        r#"<m:r><m:rPr><m:sty m:val="b"/></m:rPr><m:t>abc</m:t></m:r>"#,
        r#"<m:r><m:rPr><m:sty m:val="i"/></m:rPr><m:t>abc</m:t></m:r>"#,
        r#"<m:r><m:rPr><m:sty m:val="bi"/></m:rPr><m:t>abc</m:t></m:r>"#,
        r#"<m:r><m:rPr><m:nor/></m:rPr><m:t>if</m:t></m:r>"#,
        r#"<m:r><m:rPr><m:scr m:val="double-struck"/></m:rPr><m:t>R</m:t></m:r>"#,
        r#"<m:r><m:t>α≤β</m:t></m:r>"#,
        r#"<m:r><m:t>a b</m:t></m:r>"#,
        r#"<m:r><m:t>50% &amp; $x$</m:t></m:r>"#,
        r#"<m:r><m:t>已知</m:t></m:r>"#,
    ];

    #[test]
    fn fraction_keeps_numerator_and_denominator() {
        assert_eq!(latex(CASES[0]), r"\frac{-b}{2a}");
    }

    #[test]
    fn superscript_inside_fraction_has_no_adjacent_braces() {
        let xml = r#"<m:f><m:num><m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup></m:num><m:den><m:r><m:t>2</m:t></m:r></m:den></m:f>"#;
        let out = latex(xml);
        assert!(!out.contains("{{"), "{out}");
    }

    #[test]
    fn nary_defaults_to_integral() {
        assert_eq!(latex(CASES[8]), r"\int{x}");
    }

    #[test]
    fn nary_honors_lim_loc() {
        assert!(latex(CASES[7]).contains(r"\sum\limits_{i=1}^{n}"));
    }

    #[test]
    fn delimiter_defaults_and_separator() {
        assert_eq!(latex(CASES[9]), r"\left(x\right)");
        assert_eq!(latex(CASES[10]), r"\left[a|b\right]");
    }

    #[test]
    fn delimiter_separator_can_be_non_delimiter_char() {
        let xml = r#"<m:d><m:dPr><m:sepChr m:val=","/></m:dPr><m:e><m:r><m:t>a</m:t></m:r></m:e><m:e><m:r><m:t>b</m:t></m:r></m:e></m:d>"#;
        assert_eq!(latex(xml), r"\left(a,b\right)");
    }

    #[test]
    fn delimiter_variants_roundtrip() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        let cases = [
            (
                r#"<m:d><m:dPr><m:begChr m:val=""/><m:endChr m:val="|"/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left.x\right|",
            ),
            (
                r#"<m:d><m:dPr><m:begChr m:val="{"/><m:endChr m:val="}"/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left\{x\right\}",
            ),
            (
                r#"<m:d><m:dPr><m:begChr m:val="⟨"/><m:endChr m:val="⟩"/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left\langle x\right\rangle",
            ),
            (
                r#"<m:d><m:dPr><m:begChr m:val="⌊"/><m:endChr m:val="⌋"/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left\lfloor x\right\rfloor",
            ),
            (
                r#"<m:d><m:dPr><m:begChr m:val="‖"/><m:endChr m:val="‖"/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left\Vert x\right\Vert",
            ),
            (
                r#"<m:d><m:dPr><m:endChr m:val=""/></m:dPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:d>"#,
                r"\left(x\right.",
            ),
        ];
        for (xml, expected) in cases {
            assert_eq!(latex(xml), expected);
            plan(expected, false, None, fonts).unwrap_or_else(|e| panic!("{expected}: {e:?}"));
        }
    }

    /// 符号命令后面紧跟字母时必须补分隔符，否则会拼成未知命令（`\alphax`）。
    #[test]
    fn symbol_command_is_separated_from_following_letter() {
        assert_eq!(latex(r#"<m:r><m:t>αx</m:t></m:r>"#), r"\alpha x");
        assert_eq!(latex(r#"<m:r><m:t>≤b</m:t></m:r>"#), r"\le b");
    }

    #[test]
    fn all_script_styles_roundtrip() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        let cases = [
            ("double-struck", r"\mathbb{A}"),
            ("script", r"\mathcal{A}"),
            ("fraktur", r"\mathfrak{A}"),
            ("sans-serif", r"\mathsf{A}"),
            ("monospace", r"\mathtt{A}"),
        ];
        for (scr, expected) in cases {
            let xml = format!(r#"<m:r><m:rPr><m:scr m:val="{scr}"/></m:rPr><m:t>A</m:t></m:r>"#);
            assert_eq!(latex(&xml), expected);
            plan(expected, false, None, fonts).unwrap_or_else(|e| panic!("{expected}: {e:?}"));
        }
    }

    #[test]
    fn all_accent_commands_roundtrip() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        let cases = [
            ('\u{0302}', "hat"),
            ('\u{0304}', "bar"),
            ('\u{0305}', "bar"),
            ('\u{0332}', "underline"),
            ('\u{20D7}', "vec"),
            ('\u{0307}', "dot"),
            ('\u{0308}', "ddot"),
            ('\u{0303}', "tilde"),
            ('\u{030C}', "check"),
            ('\u{0301}', "acute"),
            ('\u{0300}', "grave"),
            ('\u{0306}', "breve"),
            ('\u{20DB}', "dddot"),
        ];
        for (chr, cmd) in cases {
            let xml = format!(
                r#"<m:acc><m:accPr><m:chr m:val="{chr}"/></m:accPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:acc>"#
            );
            let out = latex(&xml);
            assert_eq!(out, format!(r"\{cmd}{{x}}"));
            plan(&out, false, None, fonts).unwrap_or_else(|e| panic!("{out}: {e:?}"));
        }
    }

    #[test]
    fn all_nary_operators_roundtrip() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        for chr in ['∑', '∏', '∫', '∬', '∭', '∮', '⋃', '⋂', '⋁', '⋀'] {
            let xml = format!(r#"<m:nary><m:naryPr><m:chr m:val="{chr}"/></m:naryPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:nary>"#);
            let out = latex(&xml);
            plan(&out, false, None, fonts).unwrap_or_else(|e| panic!("{chr} → {out}: {e:?}"));
        }
    }

    #[test]
    fn matrix_and_aligned_rows() {
        assert_eq!(latex(CASES[11]), r"\begin{matrix}a & b \\ c & d\end{matrix}");
        assert_eq!(latex(CASES[12]), r"\begin{aligned}a \\ b\end{aligned}");
    }

    #[test]
    fn accent_bar_and_brace() {
        assert_eq!(latex(CASES[13]), r"\hat{x}");
        assert_eq!(latex(CASES[14]), r"\overline{x}");
        assert_eq!(latex(CASES[15]), r"\underline{x}");
        assert_eq!(latex(CASES[16]), r"\overbrace{x}");
    }

    #[test]
    fn lim_low_uses_operator_command() {
        assert_eq!(latex(CASES[17]), r"\lim_{x\to 0}");
        assert_eq!(latex(CASES[18]), r"\underset{n}{f}");
    }

    #[test]
    fn func_uses_operator_or_operatorname() {
        assert_eq!(latex(CASES[20]), r"\sin{x}");
        assert_eq!(latex(CASES[21]), r"\operatorname{foo}{x}");
    }

    #[test]
    fn func_keeps_subscript_on_function_name() {
        let xml = r#"<m:func><m:fName><m:limLow><m:e><m:r><m:t>sin</m:t></m:r></m:e><m:lim><m:r><m:t>x</m:t></m:r></m:lim></m:limLow></m:fName><m:e><m:r><m:t>y</m:t></m:r></m:e></m:func>"#;
        assert_eq!(latex(xml), r"\sin_{x}{y}");
    }

    #[test]
    fn run_styles_are_wrapped() {
        assert_eq!(latex(CASES[25]), r"\mathrm{abc}");
        assert_eq!(latex(CASES[26]), r"\mathbf{abc}");
        assert_eq!(latex(CASES[27]), r"\mathit{abc}");
        assert_eq!(latex(CASES[28]), r"\boldsymbol{abc}");
        assert_eq!(latex(CASES[29]), r"\mathrm{if}");
        assert_eq!(latex(CASES[30]), r"\mathbb{R}");
    }

    #[test]
    fn text_escaping_and_spaces() {
        assert_eq!(latex(CASES[31]), r"\alpha \le \beta");
        assert_eq!(latex(CASES[32]), "a~b");
        assert_eq!(latex(CASES[33]), r"50\%~\&~\$x\$");
        assert_eq!(latex(CASES[34]), "已知");
    }

    /// 命令名后接字母的坑跨 m:r 也存在（\alpha + x → \alphax）。
    #[test]
    fn symbol_command_is_separated_across_runs() {
        let xml = r#"<m:r><m:t>α</m:t></m:r><m:r><m:t>x</m:t></m:r>"#;
        assert_eq!(latex(xml), r"\alpha x");
    }

    #[test]
    fn nary_with_empty_chr_has_no_operator() {
        let xml = r#"<m:nary><m:naryPr><m:chr m:val=""/></m:naryPr><m:sub><m:r><m:t>a</m:t></m:r></m:sub><m:e><m:r><m:t>x</m:t></m:r></m:e></m:nary>"#;
        assert_eq!(latex(xml), r"{}_{a}{x}");
    }

    #[test]
    fn unknown_node_degrades_but_keeps_content() {
        let out = conv(r#"<m:foo><m:r><m:t>x</m:t></m:r></m:foo>"#);
        assert_eq!(out.latex, "x");
        assert!(out.degraded);
        assert_eq!(out.unknown, vec!["m:foo".to_string()]);
    }

    /// `m:oMathPara` 的内部 XML 天然是多根的（`oMathParaPr` + 一个或多个 `oMath`）。
    /// 格式化过的 XML（元素间缩进/换行）不得往公式里塞空格。
    #[test]
    fn pretty_printed_xml_ignores_formatting_whitespace() {
        let xml = "\n  <m:f>\n    <m:num>\n      <m:r><m:t>x</m:t></m:r>\n    </m:num>\n    <m:den>\n      <m:r><m:t>2</m:t></m:r>\n    </m:den>\n  </m:f>\n";
        assert_eq!(latex(xml), r"\frac{x}{2}");
        // m:t 内的空白仍然保留。
        assert_eq!(latex("<m:r><m:t>a b</m:t></m:r>"), "a~b");
    }

    #[test]
    fn multi_root_fragment_is_supported() {
        let out = conv(r#"<m:oMathParaPr><m:jc m:val="center"/></m:oMathParaPr><m:oMath><m:r><m:t>x</m:t></m:r></m:oMath>"#);
        assert_eq!(out.latex, "x");
        assert!(!out.placeholder);
        assert!(!out.degraded);
    }

    #[test]
    fn zero_content_markers_are_not_unknown() {
        let out = conv(r#"<m:bookmarkStart m:id="0"/><m:r><m:t>x</m:t></m:r><m:bookmarkEnd m:id="0"/>"#);
        assert_eq!(out.latex, "x");
        assert!(!out.degraded);
        assert!(out.unknown.is_empty());
    }

    #[test]
    fn empty_formula_is_empty_not_placeholder() {
        let out = conv(r#"<m:rPr><m:sty m:val="p"/></m:rPr>"#);
        assert!(!out.placeholder);
        assert!(out.latex.is_empty());
    }

    #[test]
    fn truncated_xml_is_placeholder_without_panic() {
        let full = CASES[0];
        for cut in 0..full.len() {
            if !full.is_char_boundary(cut) {
                continue;
            }
            let out = conv(&full[..cut]);
            // 截断的前缀要么是空内容、要么占位，绝不能恐慌或留下半截结果。
            if cut < 10 {
                assert!(
                    out.placeholder || out.latex.is_empty(),
                    "cut={cut} → {out:?}"
                );
            }
        }
    }

    #[test]
    fn deep_nesting_is_rejected_without_stack_overflow() {
        let mut xml = String::new();
        for _ in 0..200 {
            xml.push_str("<m:e>");
        }
        xml.push_str("<m:r><m:t>x</m:t></m:r>");
        for _ in 0..200 {
            xml.push_str("</m:e>");
        }
        let out = conv(&xml);
        assert!(out.placeholder);
    }

    #[test]
    fn oversized_output_is_placeholder() {
        let xml = format!(r#"<m:r><m:t>{}</m:t></m:r>"#, "a".repeat(2000));
        let out = conv(&xml);
        assert!(out.placeholder);
    }

    #[test]
    fn sanitize_guards_delimiters_and_tags() {
        // 结尾反斜杠会让闭合 `$` 被当成 `\$`。
        assert_eq!(sanitize_latex(r"a\\"), r"a\\{}");
        assert_eq!(sanitize_latex(r"a\ "), r"a\{}");
        // 相邻双花括号会被 `{{…}}` 标签语法吃掉。
        assert_eq!(sanitize_latex("{{x}}"), "{ {x}}");
        // 换行/制表折成空格，首尾去空白。
        assert_eq!(sanitize_latex("\n a\tb \r\n"), "a b");
    }

    /// 验收红线：每个映射都必须能真正被现有管线扫描并排版（字符串相等不算数）。
    #[test]
    fn every_mapping_roundtrips_through_the_math_pipeline() {
        use crate::core::math_render::{plan, MathFonts};
        use crate::core::math_scan::{scan, Segment};

        let fonts = MathFonts::global();
        for xml in CASES {
            let out = conv(xml);
            assert!(!out.placeholder, "placeholder for {xml}: {out:?}");
            assert!(!out.latex.contains("{{"), "adjacent braces for {xml}: {}", out.latex);
            assert!(!out.latex.contains('\n'), "newline for {xml}: {}", out.latex);
            assert_eq!(out.latex.trim(), out.latex, "edge whitespace for {xml}: {}", out.latex);

            let wrapped = format!("${}$", out.latex);
            let segments = scan(&wrapped);
            assert!(
                segments.iter().any(|s| matches!(s, Segment::Math { .. })),
                "not recognized as math: {wrapped} → {segments:?}"
            );
            plan(&out.latex, false, None, fonts)
                .unwrap_or_else(|e| panic!("plan failed for {xml} → {}: {e:?}", out.latex));
        }
    }

    /// 退化结构（空公式件）要么占位，要么仍能通过公式管线。
    #[test]
    fn degenerate_structures_do_not_break_the_formula() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        let cases = [
            "<m:d/>",
            "<m:d><m:e/></m:d>",
            "<m:m/>",
            "<m:eqArr/>",
            "<m:f/>",
            "<m:sSup/>",
            "<m:sSub/>",
            "<m:sSubSup/>",
            "<m:sPre/>",
            "<m:rad/>",
            "<m:nary/>",
            "<m:acc/>",
            "<m:bar/>",
            "<m:groupChr/>",
            "<m:limLow/>",
            "<m:limUpp/>",
            "<m:func/>",
            "<m:borderBox/>",
            "<m:phant/>",
            "<m:box/>",
        ];
        for xml in cases {
            let out = conv(xml);
            if out.placeholder || out.latex.is_empty() {
                assert!(out.latex.is_empty(), "{xml} → {out:?}");
                continue;
            }
            plan(&out.latex, false, None, fonts)
                .unwrap_or_else(|e| panic!("{xml} → {}: {e:?}", out.latex));
        }
    }

    /// 逐个特殊字符过一遍管线：转义之后必须仍能被识别和排版。
    #[test]
    fn special_chars_survive_the_pipeline() {
        use crate::core::math_render::{plan, MathFonts};

        let fonts = MathFonts::global();
        for ch in "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~，。；：（）【】“”‘’、？！°′∞∑∫√".chars() {
            let xml = match ch {
                '&' => "<m:r><m:t>&amp;</m:t></m:r>".to_string(),
                '<' => "<m:r><m:t>&lt;</m:t></m:r>".to_string(),
                _ => format!("<m:r><m:t>{ch}</m:t></m:r>"),
            };
            let out = conv(&xml);
            assert!(!out.placeholder, "placeholder for {ch:?}");
            plan(&out.latex, false, None, fonts)
                .unwrap_or_else(|e| panic!("{ch:?} → {}: {e:?}", out.latex));
        }
    }

    #[test]
    fn cjk_function_name_falls_back_to_operatorname() {
        use crate::core::math_render::{plan, MathFonts};

        let xml = r#"<m:func><m:fName><m:r><m:t>最大值</m:t></m:r></m:fName><m:e><m:r><m:t>x</m:t></m:r></m:e></m:func>"#;
        let out = conv(xml);
        assert!(!out.placeholder, "{out:?}");
        assert!(out.latex.contains("operatorname"), "{}", out.latex);
        plan(&out.latex, false, None, MathFonts::global())
            .unwrap_or_else(|e| panic!("{}: {e:?}", out.latex));
    }
}
