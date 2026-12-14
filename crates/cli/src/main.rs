//! 手写模拟器命令行接口（CLI）。
//!
//! 无 GUI、无状态：每次调用带完整参数与显式输出路径，所有读写都受
//! `--allow-read` / `--allow-write` 根目录限制。子命令与 MCP 工具一一对应，
//! 真正的实现在 `handwrite_sim_api::agent`。
//!
//! 用法示例：
//! `handwrite-sim-cli render --params p.json --out out --allow-write out`

use std::path::PathBuf;

use handwrite_sim_api::agent::{self, FilePolicy};
use handwrite_sim_api::params::UiParams;

const USAGE: &str = "\
用法：handwrite-sim-cli <命令> [选项]

命令：
  capabilities                     输出接口能力说明（JSON）
  validate                         校验 --params 并回显规范化后的参数
  render                           渲染预览页 PNG 到 --out 目录
  export-png                       全分辨率导出 PNG 到 --out 目录
  export-pdf                       导出 PDF 到 --out 文件
  measure                          测量含公式区域所需高度
  import-docx                      导入 Word 正文（文字路径）
  import-markdown                  导入 Markdown 正文（标题/列表/表格/公式/图片占位）
  import-document                  导入 PDF/Word 文档底图到 --out 目录
  list-fonts                       列出系统字体
  detect-grid                      识别背景稿纸的格子（--background）

选项：
  --params <文件|->                参数 JSON（UiParams，camelCase）；- 表示标准输入
  --out <路径>                     输出目录或文件（随命令而定）
  --input <路径>                   导入命令的输入文件
  --seed <整数>                    渲染随机种子（默认 0）
  --font <路径>                    覆盖参数里的 fontPath
  --background <路径>              覆盖参数里的 backgroundPath；detect-grid 用它指定背景
  --out-params <文件>              import-docx / import-markdown 时额外写出一份可直接使用的 UiParams
  --font-size <数值>               import-docx / import-markdown 的渲染字号（默认 36）
  --extract-regions                import-document 时识别高亮填空区域（默认）
  --no-extract-regions             import-document 时只出底图
  --overwrite                      允许覆盖已有文件
  --allow-read <目录>              允许读取的根目录（可重复；缺省为当前目录）
  --allow-write <目录>             允许写入的根目录（可重复；缺省为当前目录）
  -h, --help                       显示本帮助
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    match run(&args) {
        Ok(out) => println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default()),
        Err(err) => {
            eprintln!("错误：{err}");
            std::process::exit(1);
        }
    }
}

/// 参数解析结果。
#[derive(Debug, Default, Clone, PartialEq)]
struct Options {
    command: String,
    params: Option<String>,
    out: Option<String>,
    input: Option<String>,
    seed: u64,
    font_size: f32,
    font: Option<String>,
    background: Option<String>,
    out_params: Option<String>,
    extract_regions: bool,
    overwrite: bool,
    allow_read: Vec<PathBuf>,
    allow_write: Vec<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        font_size: 36.0,
        extract_regions: true,
        ..Options::default()
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--params" => o.params = Some(next(&mut it, arg)?),
            "--out" => o.out = Some(next(&mut it, arg)?),
            "--input" => o.input = Some(next(&mut it, arg)?),
            "--seed" => {
                o.seed = next(&mut it, arg)?
                    .parse()
                    .map_err(|_| "--seed 需要非负整数".to_string())?
            }
            "--font-size" => {
                o.font_size = next(&mut it, arg)?
                    .parse()
                    .map_err(|_| "--font-size 需要数值".to_string())?
            }
            "--font" => o.font = Some(next(&mut it, arg)?),
            "--background" => o.background = Some(next(&mut it, arg)?),
            "--out-params" => o.out_params = Some(next(&mut it, arg)?),
            "--extract-regions" => o.extract_regions = true,
            "--no-extract-regions" => o.extract_regions = false,
            "--overwrite" => o.overwrite = true,
            "--allow-read" => o.allow_read.push(PathBuf::from(next(&mut it, arg)?)),
            "--allow-write" => o.allow_write.push(PathBuf::from(next(&mut it, arg)?)),
            other if other.starts_with('-') => return Err(format!("未知选项：{other}")),
            other => {
                if !o.command.is_empty() {
                    return Err(format!("只能指定一个命令（多余：{other}）"));
                }
                o.command = other.to_string();
            }
        }
    }
    if o.command.is_empty() {
        return Err("缺少命令（-h 查看帮助）".to_string());
    }
    Ok(o)
}

fn next(it: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    it.next().cloned().ok_or_else(|| format!("{flag} 缺少取值"))
}

fn read_params(o: &Options) -> Result<UiParams, String> {
    let raw = match o.params.as_deref() {
        Some("-") => {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                .map_err(|e| format!("读取标准输入失败：{e}"))?;
            buf
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("读取参数文件失败 {path}：{e}"))?,
        None => return Err("该命令需要 --params".to_string()),
    };
    let mut p: UiParams =
        serde_json::from_str(&raw).map_err(|e| format!("参数 JSON 解析失败：{e}"))?;
    if let Some(font) = &o.font {
        p.font_path = font.clone();
    }
    if let Some(bg) = &o.background {
        // 换纸后旧格子坐标作废（与桌面端一致），否则会拿 A 纸的格距排 B 纸。
        if bg.trim() != p.background_path.trim() {
            p.grid = None;
        }
        p.background_path = bg.clone();
    }
    Ok(p)
}

fn required<'a>(value: Option<&'a String>, flag: &str) -> Result<&'a str, String> {
    value
        .map(|v| v.as_str())
        .ok_or_else(|| format!("该命令需要 {flag}"))
}

/// 执行一次 CLI 调用并返回结构化结果（不打印，便于测试）。
pub fn run(args: &[String]) -> Result<serde_json::Value, String> {
    let o = parse(args)?;
    let policy = FilePolicy::with_cwd_default(o.allow_read.clone(), o.allow_write.clone(), o.overwrite)?;

    match o.command.as_str() {
        "capabilities" => Ok(agent::capabilities()),
        "list-fonts" => serde_json::to_value(agent::list_fonts()).map_err(|e| e.to_string()),
        "validate" => {
            let p = read_params(&o)?;
            agent::validate_params(&p)?;
            serde_json::to_value(&p).map_err(|e| e.to_string())
        }
        "render" => {
            let p = read_params(&o)?;
            let out = required(o.out.as_ref(), "--out")?;
            serde_json::to_value(agent::render_preview(&policy, &p, out, o.seed)?)
                .map_err(|e| e.to_string())
        }
        "export-png" => {
            let p = read_params(&o)?;
            let out = required(o.out.as_ref(), "--out")?;
            serde_json::to_value(agent::export_png(&policy, &p, out, o.seed)?)
                .map_err(|e| e.to_string())
        }
        "export-pdf" => {
            let p = read_params(&o)?;
            let out = required(o.out.as_ref(), "--out")?;
            serde_json::to_value(agent::export_pdf(&policy, &p, out, o.seed)?)
                .map_err(|e| e.to_string())
        }
        "measure" => {
            let p = read_params(&o)?;
            serde_json::to_value(agent::measure_regions(&policy, &p, o.seed)?).map_err(|e| e.to_string())
        }
        "import-docx" => {
            let input = required(o.input.as_ref(), "--input")?;
            let out = agent::import_docx(&policy, input, o.font_size)?;
            if let Some(params_path) = &o.out_params {
                // 顺手写出一份可直接给 render / export-pdf 用的 UiParams，
                // 省得调用方自己拼 JSON（也避开 PowerShell JSON 往返的数组坍缩坑）。
                let p = UiParams {
                    font_path: o.font.clone().unwrap_or_default(),
                    background_path: o.background.clone().unwrap_or_default(),
                    font_size: o.font_size,
                    text: String::new(),
                    paragraphs: out.paragraphs.clone(),
                    ..UiParams::default()
                };
                let path = policy.write_file(params_path)?;
                let bytes = serde_json::to_vec_pretty(&p).map_err(|e| e.to_string())?;
                std::fs::write(&path, bytes)
                    .map_err(|e| format!("写入参数文件失败 {}：{e}", path.display()))?;
            }
            serde_json::to_value(out).map_err(|e| e.to_string())
        }
        "import-markdown" => {
            let input = required(o.input.as_ref(), "--input")?;
            // 与后端一致的非法字号兜底：输出参数里的 font_size 要与段落字号/缩进同源。
            let font_size = if o.font_size.is_finite() && o.font_size > 0.0 {
                o.font_size.max(1.0)
            } else {
                36.0
            };
            let out = agent::import_markdown(&policy, input, font_size)?;
            if let Some(params_path) = &o.out_params {
                let p = UiParams {
                    font_path: o.font.clone().unwrap_or_default(),
                    background_path: o.background.clone().unwrap_or_default(),
                    font_size,
                    text: String::new(),
                    paragraphs: out.paragraphs.clone(),
                    ..UiParams::default()
                };
                let path = policy.write_file(params_path)?;
                let bytes = serde_json::to_vec_pretty(&p).map_err(|e| e.to_string())?;
                std::fs::write(&path, bytes)
                    .map_err(|e| format!("写入参数文件失败 {}：{e}", path.display()))?;
            }
            serde_json::to_value(out).map_err(|e| e.to_string())
        }
        "import-document" => {
            let input = required(o.input.as_ref(), "--input")?;
            let out = required(o.out.as_ref(), "--out")?;
            serde_json::to_value(agent::import_document(
                &policy,
                input,
                out,
                o.extract_regions,
            )?)
            .map_err(|e| e.to_string())
        }
        "detect-grid" => {
            let background = required(o.background.as_ref(), "--background")?;
            serde_json::to_value(agent::detect_grid(&policy, background)?)
                .map_err(|e| e.to_string())
        }
        other => Err(format!("未知命令：{other}（-h 查看帮助）")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn parses_common_options() {
        let o = parse(&args(
            "render --params p.json --out out --seed 7 --overwrite --allow-write out --allow-read in",
        ))
        .unwrap();
        assert_eq!(o.command, "render");
        assert_eq!(o.params.as_deref(), Some("p.json"));
        assert_eq!(o.out.as_deref(), Some("out"));
        assert_eq!(o.seed, 7);
        assert!(o.overwrite);
        assert_eq!(o.allow_write, vec![PathBuf::from("out")]);
        assert_eq!(o.allow_read, vec![PathBuf::from("in")]);
    }

    #[test]
    fn parses_out_params() {
        let o = parse(&args("import-docx --input a.docx --out-params p.json")).unwrap();
        assert_eq!(o.out_params.as_deref(), Some("p.json"));
    }

    #[test]
    fn import_markdown_writes_out_params() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("a.md");
        std::fs::write(&md, "# 标题\n\n正文\n").unwrap();
        let out_params = dir.path().join("p.json");
        let s = |v: &str| v.to_string();
        let out = run(&[
            s("import-markdown"),
            s("--input"),
            md.display().to_string(),
            s("--out-params"),
            out_params.display().to_string(),
            s("--font-size"),
            s("30"),
            s("--font"),
            s("C:/x.ttf"),
            s("--background"),
            s("C:/bg.png"),
            s("--allow-read"),
            dir.path().display().to_string(),
            s("--allow-write"),
            dir.path().display().to_string(),
        ])
        .unwrap();
        assert_eq!(out["paragraphs"].as_array().unwrap().len(), 2);
        let p: UiParams =
            serde_json::from_str(&std::fs::read_to_string(&out_params).unwrap()).unwrap();
        assert_eq!(p.paragraphs.len(), 2);
        assert_eq!(p.font_path, "C:/x.ttf");
        assert_eq!(p.font_size, 30.0);
    }

    #[test]
    fn rejects_unknown_option_and_missing_value() {
        assert!(parse(&args("render --nope")).is_err());
        assert!(parse(&args("render --params")).is_err());
        assert!(parse(&args("render extra")).is_err());
    }

    #[test]
    fn capabilities_and_fonts_run_without_files() {
        let cap = run(&args("capabilities")).unwrap();
        assert_eq!(cap["protocols"][0], "mcp-stdio");
        let fonts = run(&args("list-fonts")).unwrap();
        assert!(fonts.is_array());
    }

    #[test]
    fn validate_reads_params_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        std::fs::write(&path, br#"{"fontSize":36,"lineSpacing":48}"#).unwrap();
        let out = run(&args(&format!(
            "validate --params {} --allow-read {}",
            path.display(),
            dir.path().display()
        )));
        // 缺字体/背景时校验会失败，但错误必须是可读的参数错误，而不是读取失败。
        let err = out.unwrap_err();
        assert!(err.contains("参数错误"), "{err}");
    }

    #[test]
    fn background_override_clears_stale_grid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        std::fs::write(
            &path,
            r#"{
              "backgroundPath": "old.png",
              "grid": { "x0": 1, "y0": 2, "cellW": 30, "rowStep": 40, "cellH": 30, "cols": 5, "rows": 5, "center": true }
            }"#,
        )
        .unwrap();
        let o = parse(&[
            "render".to_string(),
            "--params".to_string(),
            path.display().to_string(),
            "--background".to_string(),
            "new.png".to_string(),
        ])
        .unwrap();
        let p = read_params(&o).unwrap();
        assert_eq!(p.background_path, "new.png");
        assert!(p.grid.is_none(), "CLI 换纸后旧格子坐标必须作废");

        // 同一个背景路径只是原样覆盖时保留 grid
        let o2 = parse(&[
            "render".to_string(),
            "--params".to_string(),
            path.display().to_string(),
            "--background".to_string(),
            "old.png".to_string(),
        ])
        .unwrap();
        let p2 = read_params(&o2).unwrap();
        assert!(p2.grid.is_some());
    }
}
