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

fn arg_seed(args: &Value, default: u64) -> u64 {
    args.get("seed").and_then(Value::as_u64).unwrap_or(default)
}

/// 工具分发（与 CLI 子命令同源）。
fn call_tool(policy: &FilePolicy, name: &str, args: &Value, default_seed: u64) -> Result<Value, String> {
    match name {
        "capabilities" => Ok(agent::capabilities()),
        "list_fonts" => json_value(agent::list_fonts()),
        "validate_params" => {
            let p = arg_params(args)?;
            agent::validate_params(&p)?;
            json_value(p)
        }
        "render_preview" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outDir")?;
            agent::render_preview(policy, &p, &out, arg_seed(args, default_seed)).and_then(json_value)
        }
        "export_png" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outDir")?;
            agent::export_png(policy, &p, &out, arg_seed(args, default_seed)).and_then(json_value)
        }
        "export_pdf" => {
            let p = arg_params(args)?;
            let out = arg_str(args, "outPath")?;
            agent::export_pdf(policy, &p, &out, arg_seed(args, default_seed)).and_then(json_value)
        }
        "measure_regions" => {
            let p = arg_params(args)?;
            agent::measure_regions(policy, &p, arg_seed(args, default_seed)).and_then(json_value)
        }
        "import_docx" => {
            let input = arg_str(args, "inputPath")?;
            let font_size = args.get("fontSize").and_then(Value::as_f64).unwrap_or(36.0) as f32;
            agent::import_docx(policy, &input, font_size).and_then(json_value)
        }
        "import_document" => {
            let input = arg_str(args, "inputPath")?;
            let out = arg_str(args, "outDir")?;
            let extract = args
                .get("extractRegions")
                .and_then(Value::as_bool)
                .unwrap_or(true);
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
        let resp = call(
            &server,
            json!({
                "jsonrpc":"2.0","id":6,"method":"tools/call",
                "params":{"name":"import_docx","arguments":{"inputPath": file.to_string_lossy()}}
            }),
        );
        assert_eq!(resp["result"]["isError"], true);
        assert!(resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("拒绝读取"));
    }

    #[test]
    fn unknown_method_is_json_rpc_error() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path());
        let resp = call(&server, json!({"jsonrpc":"2.0","id":7,"method":"nope"}));
        assert_eq!(resp["error"]["code"], -32601);
    }
}
