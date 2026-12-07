//! 公式切分：把一段文字切成 `文字 | 公式` 片段。
//!
//! 语法按 `docs/superpowers/specs/2026-12-04-latex-formula-design.md` §2.1 实现
//! （对齐 pandoc，避免把日常美元金额误判成公式）：
//!
//! - `$…$` 行内公式、`$$…$$` 独立公式；
//! - 开始 `$` 后面、结束 `$` 前面不能是空白；结束 `$` 后面不能紧跟数字；
//! - `$…$` 内不能有换行；`$$…$$` 必须在同一段内闭合；
//! - `\$` 输出普通的 `$`；落单的 `$` 当普通字符；
//! - `\(…\)` / `\[…\]` 自动当作对应的两种写法处理。
//!
//! `math_enabled = false` 时本模块不被调用（调用方第一层判掉），
//! 这样"关开关 = 零成本回到旧路径"，扫描器里不必再加分支。

use std::borrow::Cow;

/// 一段文字的切片结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Segment<'a> {
    /// 普通文字（`\$` 已还原成 `$`，所以可能是 `Cow::Owned`）。
    Text(Cow<'a, str>),
    /// 公式源码（不含定界符）。
    Math {
        src: &'a str,
        display: bool,
        /// 定界符在原文本中的字节偏移（诊断定位用）。
        start: usize,
    },
}

/// 按 §2.1 的规则切分一段文字。没有任何公式时返回单个 `Text`。
pub fn scan(text: &str) -> Vec<Segment<'_>> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out: Vec<Segment<'_>> = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;

    while i < chars.len() {
        let (off, ch) = chars[i];

        // `\$` → 普通 `$`（不开启公式）
        if ch == '\\' && chars.get(i + 1).map(|c| c.1) == Some('$') {
            buf.push('$');
            i += 2;
            continue;
        }
        // `\(…\)` / `\[…\]`
        if ch == '\\' && matches!(chars.get(i + 1).map(|c| c.1), Some('(' | '[')) {
            let display = chars[i + 1].1 == '[';
            let close = if display { ']' } else { ')' };
            if let Some((src, next)) = scan_escaped_delim(text, &chars, i + 2, close) {
                flush_text(&mut out, &mut buf);
                out.push(Segment::Math { src, display, start: off });
                i = next;
                continue;
            }
        }
        // `$$…$$` / `$…$`
        if ch == '$' {
            if let Some((src, display, next)) = scan_dollar(text, &chars, i) {
                flush_text(&mut out, &mut buf);
                out.push(Segment::Math { src, display, start: off });
                i = next;
                continue;
            }
        }

        buf.push(ch);
        i += 1;
    }
    flush_text(&mut out, &mut buf);
    out
}

/// 快速判断：文本里是否有公式（没有就完全走旧路径）。
pub fn contains_math(text: &str) -> bool {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i].1;
        if ch == '\\' && matches!(chars.get(i + 1).map(|c| c.1), Some('$' | '(' | '[')) {
            if chars[i + 1].1 == '$' {
                i += 2;
                continue;
            }
            let display = chars[i + 1].1 == '[';
            let close = if display { ']' } else { ')' };
            if scan_escaped_delim(text, &chars, i + 2, close).is_some() {
                return true;
            }
            i += 2;
            continue;
        }
        if ch == '$' && scan_dollar(text, &chars, i).is_some() {
            return true;
        }
        i += 1;
    }
    false
}

fn flush_text<'a>(out: &mut Vec<Segment<'a>>, buf: &mut String) {
    if !buf.is_empty() {
        out.push(Segment::Text(Cow::Owned(std::mem::take(buf))));
    }
}

/// `$…$` / `$$…$$`：`i` 指向开头的 `$`。成功时返回（源码、是否独立、下一位置）。
fn scan_dollar<'a>(text: &'a str, chars: &[(usize, char)], i: usize) -> Option<(&'a str, bool, usize)> {
    let display = chars.get(i + 1).map(|c| c.1) == Some('$');
    let body_start = if display { i + 2 } else { i + 1 };

    // 开始定界符后面不能是空白（`$ x $` 不算公式）
    let first = chars.get(body_start)?.1;
    if first.is_whitespace() {
        return None;
    }
    let mut j = body_start;
    while j < chars.len() {
        let c = chars[j].1;
        if c == '\n' {
            return None; // 公式不能跨行
        }
        if c == '\\' && chars.get(j + 1).map(|n| n.1) == Some('$') {
            j += 2; // 公式里的 `\$` 是字面量
            continue;
        }
        if c == '$' {
            let is_close = if display {
                chars.get(j + 1).map(|n| n.1) == Some('$')
            } else {
                true
            };
            if is_close {
                let next = if display { j + 2 } else { j + 1 };
                return finish_dollar(text, chars, body_start, j, display, next);
            }
            j += 1;
            continue;
        }
        j += 1;
    }
    None
}

fn finish_dollar<'a>(
    text: &'a str,
    chars: &[(usize, char)],
    body_start: usize,
    close: usize,
    display: bool,
    next: usize,
) -> Option<(&'a str, bool, usize)> {
    let last = chars.get(close.checked_sub(1)?)?.1;
    if last.is_whitespace() {
        return None; // 结束 `$` 前面不能是空白
    }
    if chars.get(next).is_some_and(|c| c.1.is_ascii_digit()) {
        return None; // 结束 `$` 后面不能紧跟数字（`$5 和 $6`）
    }
    let start_byte = chars.get(body_start)?.0;
    let end_byte = chars[close].0;
    if end_byte <= start_byte {
        return None; // 空公式按普通文字处理
    }
    Some((&text[start_byte..end_byte], display, next))
}

/// `\(…\)` / `\[…\]`：`i` 指向定界符之后。
fn scan_escaped_delim<'a>(
    text: &'a str,
    chars: &[(usize, char)],
    i: usize,
    close: char,
) -> Option<(&'a str, usize)> {
    let start_byte = chars.get(i)?.0;
    let mut j = i;
    while j < chars.len() {
        let c = chars[j].1;
        if c == '\n' {
            return None;
        }
        if c == '\\' && chars.get(j + 1).map(|n| n.1) == Some(close) {
            let end_byte = chars[j].0;
            if end_byte <= start_byte {
                return None;
            }
            return Some((&text[start_byte..end_byte], j + 2));
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(text: &str) -> Vec<String> {
        scan(text)
            .into_iter()
            .map(|s| match s {
                Segment::Text(t) => format!("T:{t}"),
                Segment::Math { src, display, .. } => {
                    format!("{}:{src}", if display { "D" } else { "M" })
                }
            })
            .collect()
    }

    #[test]
    fn inline_formula_is_split_out() {
        assert_eq!(texts("成本 $a+b$ 元"), vec!["T:成本 ", "M:a+b", "T: 元"]);
    }

    #[test]
    fn display_formula_is_split_out() {
        assert_eq!(texts("$$x^2$$"), vec!["D:x^2"]);
    }

    #[test]
    fn lone_dollar_is_literal() {
        assert_eq!(texts("价格 5$ 一公斤"), vec!["T:价格 5$ 一公斤"]);
        assert_eq!(texts("$ x $"), vec!["T:$ x $"]);
    }

    #[test]
    fn dollar_before_digit_is_not_math() {
        assert_eq!(texts("我有 $5 和 $6"), vec!["T:我有 $5 和 $6"]);
    }

    #[test]
    fn escaped_dollar_is_literal() {
        assert_eq!(texts(r"美元 \$x\$ 符号"), vec!["T:美元 $x$ 符号"]);
    }

    #[test]
    fn formula_cannot_span_lines() {
        assert_eq!(texts("$a\nb$"), vec!["T:$a\nb$"]);
    }

    #[test]
    fn escaped_delimiters_are_supported() {
        assert_eq!(texts(r"行内 \(a+b\) 结束"), vec!["T:行内 ", "M:a+b", "T: 结束"]);
        assert_eq!(texts(r"\[a^2\]"), vec!["D:a^2"]);
    }

    #[test]
    fn contains_math_matches_scan() {
        assert!(contains_math("$x$"));
        assert!(!contains_math("没有公式"));
        assert!(!contains_math("$ x $"));
        assert!(contains_math(r"\(x\)"));
    }

    #[test]
    fn adjacent_formulas() {
        assert_eq!(texts("$a$$b$"), vec!["M:a", "M:b"]);
    }

    /// `contains_math` 与 `scan` 必须给出同一个判断（快速路径不能与切分规则分叉）。
    #[test]
    fn contains_math_agrees_with_scan_on_tricky_inputs() {
        let cases = [
            "",
            "$",
            "$$",
            "$x$",
            "$$x$$",
            "$ x $",
            "$5 和 $6",
            r"\$x\$",
            r"\(x\)",
            r"\[x\]",
            "$a\nb$",
            "成本 $a+b$ 元",
            "落单 $ 符号",
            "$$a$b$$",
        ];
        for case in cases {
            let scanned = scan(case)
                .iter()
                .any(|s| matches!(s, Segment::Math { .. }));
            assert_eq!(contains_math(case), scanned, "case {case:?}");
        }
    }
}
