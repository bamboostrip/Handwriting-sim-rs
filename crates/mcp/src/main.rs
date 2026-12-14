//! 手写模拟器 MCP 服务（stdio）。
//!
//! 协议：JSON-RPC 2.0 over stdio，每行一条消息（MCP stdio transport）。
//! 只实现本地 Agent 需要的最小子集：`initialize`、`ping`、`tools/list`、
//! `tools/call`。工具实现在 `handwrite_sim_api::agent`，本文件只做协议与
//! 参数校验/超时包装。
//!
//! 启动示例：
//! `handwrite-sim-mcp --allow-read D:\docs --allow-write D:\out`

use std::path::PathBuf;
use std::time::Duration;

use handwrite_sim_api::agent::{self, FilePolicy};
use handwrite_sim_api::params::UiParams;
use serde_json::{json, Value};

const PROTOCOL_VERSION: &str = "2024-11-05";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    let (policy, seed, timeout) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("错误：{e}");
            std::process::exit(2);
        }
    };
    let server = Server::new(policy, seed, timeout);

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::BufRead::read_line(&mut stdin.lock(), &mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(e) => {
                eprintln!("读取标准输入失败：{e}");
                break;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => server.handle(msg),
            Err(e) => Some(error_response(
                Value::Null,
                -32700,
                &format!("JSON 解析失败：{e}"),
            )),
        };
        if let Some(resp) = response {
            use std::io::Write;
            if writeln!(stdout, "{resp}").and_then(|_| stdout.flush()).is_err() {
                break;
            }
        }
    }
}

const USAGE: &str = "\
用法：handwrite-sim-mcp [选项]

MCP 服务（stdio），工具与 handwrite-sim-cli 子命令一一对应。

选项：
  --allow-read <目录>     允许读取的根目录（可重复；缺省为当前目录）
  --allow-write <目录>    允许写入的根目录（可重复；缺省为当前目录）
  --overwrite             允许覆盖已有文件
  --seed <整数>           默认随机种子（默认 0）
  --timeout-secs <整数>   单次工具调用超时秒数（默认 120）
  -h, --help              显示本帮助
";

// ---------------------------------------------------------------- 协议

/// MCP 服务状态：文件权限、默认种子与超时。
pub struct Server {
    policy: FilePolicy,
    seed: u64,
    timeout: Duration,
}

impl Server {
    pub fn new(policy: FilePolicy, seed: u64, timeout: Duration) -> Self {
        Self { policy, seed, timeout }
    }

    /// 处理一条 JSON-RPC 消息；通知（无 id）返回 None。
    pub fn handle(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let id = id?; // 通知：不需要回复

        let result = match method {
            "initialize" => Ok(initialize_result(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.tools_call(&params),
            other => Err((
                -32601,
                format!("不支持的方法：{other}"),
            )),
        };
        Some(match result {
            Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
            Err((code, message)) => error_response(id, code, &message),
        })
    }

    fn tools_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "tools/call 缺少 name".to_string()))?;
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        match self.call_tool_with_timeout(name, args) {
            Ok(payload) => Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&payload).unwrap_or_default() }],
                "isError": false,
            })),
            Err(err) => Ok(json!({
                "content": [{ "type": "text", "text": err }],
                "isError": true,
            })),
        }
    }

    /// 工具调用放到独立线程并加超时（渲染是同步 CPU 密集操作）。
    fn call_tool_with_timeout(&self, name: &str, args: Value) -> Result<Value, String> {
        let policy = self.policy.clone();
        let seed = self.seed;
        let name = name.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(call_tool(&policy, &name, &args, seed));
        });
        match rx.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("操作超时（{} 秒）", self.timeout.as_secs()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("内部错误：工具线程异常退出".to_string())
            }
        }
    }
}

fn initialize_result(params: &Value) -> Value {
    let version = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "handwrite-sim",
            "version": env!("CARGO_PKG_VERSION"),
        }
    })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

// ---------------------------------------------------------------- 工具

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "capabilities",
            "description": "获取接口能力、版本、平台与操作列表。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "validate_params",
            "description": "校验手写参数（与桌面端 UiParams 同构的 camelCase JSON），返回规范化后的参数。",
            "inputSchema": {
                "type": "object",
                "properties": { "params": { "type": "object", "description": "UiParams" } },
                "required": ["params"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "render_preview",
            "description": "渲染预览页 PNG 到 outDir，返回每页路径与尺寸（含公式诊断 warnings）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "params": { "type": "object", "description": "UiParams" },
                    "outDir": { "type": "string" },
                    "seed": { "type": "integer", "minimum": 0 }
                },
                "required": ["params", "outDir"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "export_png",
            "description": "全分辨率导出 PNG（0.png、1.png…）到 outDir（目录需为空或允许覆盖）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "params": { "type": "object" },
                    "outDir": { "type": "string" },
                    "seed": { "type": "integer", "minimum": 0 }
                },
                "required": ["params", "outDir"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "export_pdf",
            "description": "导出位图层 PDF 到 outPath。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "params": { "type": "object" },
                    "outPath": { "type": "string" },
                    "seed": { "type": "integer", "minimum": 0 }
                },
                "required": ["params", "outPath"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "measure_regions",
            "description": "测量每个含公式区域内容实际需要的高度（px）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "params": { "type": "object" },
                    "seed": { "type": "integer", "minimum": 0 }
                },
                "required": ["params"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "import_docx",
            "description": "导入 Word 正文（文字路径），返回段落与 Word 公式报告。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputPath": { "type": "string" },
                    "fontSize": { "type": "number" }
                },
                "required": ["inputPath"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "import_markdown",
            "description": "导入 Markdown 正文：返回 UiParams 同构的段落（标题字号 / 首行缩进 / 列表 / 代码块 / 表格 / 公式 / 图片占位），warnings 列出未支持语法。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputPath": { "type": "string" },
                    "fontSize": { "type": "number" }
                },
                "required": ["inputPath"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "import_document",
            "description": "导入 PDF/Word 文档底图到 outDir，返回页面与区域（PDF 需要 pdfium）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputPath": { "type": "string" },
                    "outDir": { "type": "string" },
                    "extractRegions": { "type": "boolean" }
                },
                "required": ["inputPath", "outDir"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_fonts",
            "description": "列出系统字体（与桌面端字体选择器同源）。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "detect_grid",
            "description": "识别背景稿纸的格子（格宽 / 行步进 / 原点 / 格数），结果可直接填进 params.grid 做一字一格排版；没有方格时返回 null。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "backgroundPath": {
                        "type": "string",
                        "description": "稿纸背景图片路径（png/jpg/webp/bmp），需在允许读取的目录内"
                    }
                },
                "required": ["backgroundPath"],
                "additionalProperties": false
            }
        }),
    ]
}

fn arg_str(args: &Value, name: &str) -> Result<String, String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("缺少参数 {name}（字符串）"))
}

fn arg_params(args: &Value) -> Result<UiParams, String> {
    let value = args.get("params").cloned().unwrap_or(Value::Null);
    if value.is_null() {
        return Err("缺少参数 params（UiParams 对象）".to_string());
    }
    serde_json::from_value(value).map_err(|e| format!("params 解析失败：{e}"))
}

fn arg_seed(args: &Value, default: u64) -> Result<u64, String> {
    match args.get("seed") {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| "seed 需要非负整数".to_string()),
    }
}

fn arg_font_size(args: &Value) -> Result<f32, String> {
    match args.get("fontSize") {
        None | Some(Value::Null) => Ok(36.0),
        Some(v) => v
            .as_f64()
            .map(|v| v as f32)
            .ok_or_else(|| "fontSize 需要数值".to_string()),
    }
}

fn arg_extract(args: &Value) -> Result<bool, String> {
    match args.get("extractRegions") {
        None | Some(Value::Null) => Ok(true),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "extractRegions 需要布尔值".to_string()),
    }
}

/// 工具分发（与 CLI 子命令同源）。
fn call_tool(policy: &FilePolicy, name: &str, args: &Value, default_seed: u64) -> Result<Value, String> {
    match name {
        "capabilities" => Ok(agent::capabilities()),
        "list_fonts" => json_value(agent::list_fonts()),
        "detect_grid" => {
            let background = arg_str(args, "backgroundPath")?;
            json_value(agent::detect_grid(policy, &background)?)
        }
        "validate_params" => {
            let p = arg_params(args)?;
            agent::validate_params(&p)?;
            json_value(p)
        }
        "render_preview" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outDir")?;
            agent::render_preview(policy, &p, &out, arg_seed(args, default_seed)?).and_then(json_value)
        }
        "export_png" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outDir")?;
            agent::export_png(policy, &p, &out, arg_seed(args, default_seed)?).and_then(json_value)
        }
        "export_pdf" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outPath")?;
            agent::export_pdf(policy, &p, &out, arg_seed(args, default_seed)?).and_then(json_value)
        }
        "measure_regions" => {
            let p = arg_params(args)?;
            agent::measure_regions(policy, &p, arg_seed(args, default_seed)?).and_then(json_value)
        }
        "import_docx" => {
            let input = arg_str(args, "inputPath")?;
            let font_size = arg_font_size(args)?;
            agent::import_docx(policy, &input, font_size).and_then(json_value)
        }
        "import_markdown" => {
            let input = arg_str(args, "inputPath")?;
            let font_size = arg_font_size(args)?;
            agent::import_markdown(policy, &input, font_size).and_then(json_value)
        }
        "import_document" => {
            let input = arg_str(args, "inputPath")?;
            let out = arg_str(args, "outDir")?;
            let extract = arg_extract(args)?;
            agent::import_document(policy, &input, &out, extract).and_then(json_value)
        }
        other => Err(format!("未知工具：{other}")),
    }
}

fn json_value<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- 启动参数

fn parse_args(args: &[String]) -> Result<(FilePolicy, u64, Duration), String> {
    let mut read = Vec::new();
    let mut write = Vec::new();
    let mut overwrite = false;
    let mut seed = 0u64;
    let mut timeout_secs = 120u64;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} 缺少取值"))
        };
        match arg.as_str() {
            "--allow-read" => read.push(PathBuf::from(value()?)),
            "--allow-write" => write.push(PathBuf::from(value()?)),
            "--overwrite" => overwrite = true,
            "--seed" => {
                seed = value()?
                    .parse()
                    .map_err(|_| "--seed 需要非负整数".to_string())?
            }
            "--timeout-secs" => {
                timeout_secs = value()?
                    .parse()
                    .map_err(|_| "--timeout-secs 需要非负整数".to_string())?
            }
            other => return Err(format!("未知选项：{other}")),
        }
    }
    let policy = FilePolicy::with_cwd_default(read, write, overwrite)?;
    Ok((policy, seed, Duration::from_secs(timeout_secs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_server(dir: &std::path::Path) -> Server {
        let policy = FilePolicy::new(
            vec![dir.to_path_buf()],
            vec![dir.to_path_buf()],
            false,
        )
        .unwrap();
        Server::new(policy, 0, Duration::from_secs(30))
    }

    fn call(server: &Server, msg: Value) -> Value {
        server.handle(msg).expect("应回复")
    }

    #[test]
    fn initialize_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(
            &server,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
        );
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
        assert_eq!(resp["result"]["serverInfo"]["name"], "handwrite-sim");

        // 通知不需要回复
        assert!(server
            .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .is_none());
    }

    #[test]
    fn tools_list_has_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(&server, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "render_preview"));
        for tool in tools {
            assert!(tool["inputSchema"].is_object(), "{tool}");
        }
    }

    #[test]
    fn tools_call_capabilities_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());

        let ok = call(
            &server,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capabilities","arguments":{}}}),
        );
        assert_eq!(ok["result"]["isError"], false);
        assert!(ok["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("render_preview"));

        let unknown = call(
            &server,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope","arguments":{}}}),
        );
        assert_eq!(unknown["result"]["isError"], true);

        let missing = call(
            &server,
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"render_preview","arguments":{}}}),
        );
        assert_eq!(missing["result"]["isError"], true);
        assert!(missing["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("params"));
    }

    #[test]
    fn import_respects_file_policy() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("x.docx");
        std::fs::write(&file, b"not a docx").unwrap();
        for (name, arguments) in [
            ("import_docx", json!({"inputPath": file.to_string_lossy()})),
            ("import_markdown", json!({"inputPath": file.to_string_lossy()})),
            (
                "import_document",
                json!({"inputPath": file.to_string_lossy(), "outDir": dir.path()}),
            ),
        ] {
            let resp = call(
                &server,
                json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
                       "params":{"name":name,"arguments":arguments}}),
            );
            assert_eq!(resp["result"]["isError"], true, "{name}: {resp}");
            assert!(
                resp["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("拒绝读取"),
                "{name}: {resp}"
            );
        }
    }

    #[test]
    fn unknown_method_is_json_rpc_error() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(&server, json!({"jsonrpc":"2.0","id":7,"method":"nope"}));
        assert_eq!(resp["error"]["code"], -32601);
    }

    // ------------------------------------------------------------ 参数 / 权限 / 真实渲染

    fn split_args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn font_path() -> Option<PathBuf> {
        [
            r"C:\Windows\Fonts\simkai.ttf",
            r"C:\Windows\Fonts\Inkfree.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    }

    fn render_params(dir: &std::path::Path, font: &std::path::Path) -> Value {
        let bg = dir.join("bg.png");
        image::RgbaImage::from_pixel(300, 400, image::Rgba([255, 255, 255, 255]))
            .save(&bg)
            .unwrap();
        json!({
            "fontPath": font.to_string_lossy(),
            "backgroundPath": bg.to_string_lossy(),
            "text": "Hello $x^2$ world",
            "fontSize": 36.0,
            "lineSpacing": 48.0,
        })
    }

    /// 读根包含字体目录，写根是临时目录。
    fn policy_for(dir: &std::path::Path, font: &std::path::Path, overwrite: bool) -> FilePolicy {
        let mut read = vec![dir.to_path_buf()];
        if let Some(parent) = font.parent() {
            read.push(parent.to_path_buf());
        }
        FilePolicy::new(read, vec![dir.to_path_buf()], overwrite).unwrap()
    }

    #[test]
    fn parse_args_rules() {
        let (_, seed, timeout) = parse_args(&[]).unwrap();
        assert_eq!(seed, 0);
        assert_eq!(timeout.as_secs(), 120);
        let (_, seed, timeout) = parse_args(&split_args("--seed 7 --timeout-secs 3")).unwrap();
        assert_eq!(seed, 7);
        assert_eq!(timeout.as_secs(), 3);
        assert!(parse_args(&split_args("--nope")).is_err());
        assert!(parse_args(&split_args("--seed x")).is_err());
        assert!(parse_args(&split_args("--allow-read")).is_err());
    }

    #[test]
    fn id_types_are_echoed() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        for id in [json!("abc"), json!(0), json!({"k": 1})] {
            let resp = call(&server, json!({"jsonrpc":"2.0","id": id, "method":"ping"}));
            assert_eq!(resp["id"], id);
            assert_eq!(resp["result"], json!({}));
        }
    }

    #[test]
    fn initialize_without_params_uses_default_version() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(&server, json!({"jsonrpc":"2.0","id":1,"method":"initialize"}));
        assert_eq!(resp["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    ///  advertised 的工具必须都有实现（不能出现"列了但没接"）。
    #[test]
    fn every_advertised_tool_is_dispatched() {
        let dir = tempfile::tempdir().unwrap();
        let policy =
            FilePolicy::new(vec![dir.path().into()], vec![dir.path().into()], false).unwrap();
        for tool in tool_definitions() {
            let name = tool["name"].as_str().unwrap();
            match call_tool(&policy, name, &json!({}), 0) {
                Ok(_) => {}
                Err(err) => assert!(!err.contains("未知工具"), "{name} 未实现：{err}"),
            }
        }
    }

    #[test]
    fn argument_type_errors_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        for args in [json!({"params": {"fontSize": "big"}}), json!({"params": []})] {
            let resp = call(
                &server,
                json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
                       "params":{"name":"validate_params","arguments":args}}),
            );
            assert_eq!(resp["result"]["isError"], true, "{resp}");
        }
    }

    #[test]
    fn render_rejects_invalid_params() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        // 缺 params
        let resp = call(
            &server,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                   "params":{"name":"render_preview","arguments":{"outDir": dir.path()}}}),
        );
        assert_eq!(resp["result"]["isError"], true);
        assert!(resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("params"));
        // params 缺字体/背景 → 参数错误
        let resp = call(
            &server,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                   "params":{"name":"render_preview","arguments":{"params":{}, "outDir": dir.path()}}}),
        );
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("参数错误"), "{text}");
    }

    #[test]
    fn render_writes_png_and_respects_overwrite() {
        let Some(font) = font_path() else {
            eprintln!("跳过：未找到系统字体");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let args = json!({
            "params": render_params(dir.path(), &font),
            "outDir": dir.path().join("out"),
            "seed": 3
        });
        let payload = call_tool(&policy, "render_preview", &args, 0).unwrap();
        let page = payload["pages"][0]["path"].as_str().unwrap();
        assert!(std::path::Path::new(page).is_file(), "{page}");
        assert!(payload["warnings"].is_array());

        // 同 seed 再写一次：默认拒绝覆盖
        let err = call_tool(&policy, "render_preview", &args, 0).unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        // 覆盖策略下允许
        let policy_over = policy_for(dir.path(), &font, true);
        call_tool(&policy_over, "render_preview", &args, 0).unwrap();
    }

    #[test]
    fn render_denies_font_outside_read_root() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy =
            FilePolicy::new(vec![dir.path().into()], vec![dir.path().into()], false).unwrap();
        let err = call_tool(
            &policy,
            "render_preview",
            &json!({"params": render_params(dir.path(), &font), "outDir": dir.path()}),
            0,
        )
        .unwrap_err();
        assert!(err.contains("拒绝读取"), "{err}");
    }

    #[test]
    fn export_pdf_writes_file() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let out = dir.path().join("out.pdf");
        let payload = call_tool(
            &policy,
            "export_pdf",
            &json!({"params": render_params(dir.path(), &font), "outPath": out}),
            0,
        )
        .unwrap();
        assert!(std::path::Path::new(payload["path"].as_str().unwrap()).is_file());
    }

    #[test]
    fn measure_regions_without_formulas_is_empty() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let payload = call_tool(
            &policy,
            "measure_regions",
            &json!({"params": render_params(dir.path(), &font)}),
            0,
        )
        .unwrap();
        assert_eq!(payload, json!([]));
    }

    #[test]
    fn chinese_output_dir_is_supported() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let out = dir.path().join("中文 输出");
        let payload = call_tool(
            &policy,
            "render_preview",
            &json!({"params": render_params(dir.path(), &font), "outDir": out}),
            0,
        )
        .unwrap();
        assert!(payload["pages"][0]["path"]
            .as_str()
            .unwrap()
            .contains("中文 输出"));
    }

    #[test]
    fn timeout_is_reported() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy =
            FilePolicy::new(vec![dir.path().into()], vec![dir.path().into()], false).unwrap();
        let server = Server::new(policy, 0, Duration::from_nanos(1));
        let resp = call(
            &server,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                   "params":{"name":"render_preview","arguments":{
                       "params": render_params(dir.path(), &font),
                       "outDir": dir.path()
                   }}}),
        );
        assert_eq!(resp["result"]["isError"], true);
        assert!(resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("超时"));
    }

    #[test]
    fn tools_call_missing_name_is_rpc_error() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(
            &server,
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{}}),
        );
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn render_denies_out_dir_outside_write_root() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let err = call_tool(
            &policy,
            "render_preview",
            &json!({"params": render_params(dir.path(), &font), "outDir": outside.path()}),
            0,
        )
        .unwrap_err();
        assert!(err.contains("拒绝写入"), "{err}");
    }

    #[test]
    fn export_png_requires_empty_dir_without_overwrite() {
        let Some(font) = font_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path(), &font, false);
        let out = dir.path().join("png");
        let args = json!({"params": render_params(dir.path(), &font), "outDir": out});
        let payload = call_tool(&policy, "export_png", &args, 0).unwrap();
        assert!(!payload["files"].as_array().unwrap().is_empty());

        let err = call_tool(&policy, "export_png", &args, 0).unwrap_err();
        assert!(err.contains("非空"), "{err}");
        let policy_over = policy_for(dir.path(), &font, true);
        call_tool(&policy_over, "export_png", &args, 0).unwrap();
    }

    #[test]
    fn argument_types_are_strict() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        for (name, arguments) in [
            ("render_preview", json!({"params": {}, "outDir": dir.path(), "seed": "x"})),
            ("import_docx", json!({"inputPath": dir.path(), "fontSize": "big"})),
            (
                "import_document",
                json!({"inputPath": dir.path(), "outDir": dir.path(), "extractRegions": 1}),
            ),
        ] {
            let resp = call(
                &server,
                json!({"jsonrpc":"2.0","id":11,"method":"tools/call",
                       "params":{"name":name,"arguments":arguments}}),
            );
            assert_eq!(resp["result"]["isError"], true, "{name}: {resp}");
        }
    }

    #[test]
    fn import_docx_fixture_parses() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omml-sample.docx");
        if !fixture.is_file() {
            eprintln!("跳过：缺少 fixture");
            return;
        }
        let policy = FilePolicy::new(
            vec![fixture.parent().unwrap().to_path_buf()],
            Vec::new(),
            false,
        )
        .unwrap();
        let payload = call_tool(
            &policy,
            "import_docx",
            &json!({"inputPath": fixture, "fontSize": 36.0}),
            0,
        )
        .unwrap();
        assert_eq!(payload["mathReport"]["equations"], 9);
        assert!(!payload["paragraphs"].as_array().unwrap().is_empty());
    }

    #[test]
    fn import_markdown_fixture_parses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        std::fs::write(&file, "# 标题\n\n正文 $x^2$\n\n- 列表项\n").unwrap();
        let policy = FilePolicy::new(
            vec![dir.path().to_path_buf()],
            Vec::new(),
            false,
        )
        .unwrap();
        let payload = call_tool(
            &policy,
            "import_markdown",
            &json!({"inputPath": file, "fontSize": 36.0}),
            0,
        )
        .unwrap();
        assert_eq!(payload["paragraphs"][0]["text"], "标题");
        assert_eq!(payload["paragraphs"][1]["indentEm"], 2.0);
        assert!(payload["paragraphs"][1]["text"]
            .as_str()
            .unwrap()
            .contains("\\(x^2\\)"));
        assert_eq!(payload["paragraphs"][2]["text"], "· 列表项");
        assert_eq!(payload["warnings"].as_array().unwrap().len(), 0);
    }
}
