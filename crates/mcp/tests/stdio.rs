//! MCP stdio 端到端测试：真正启动二进制、按行收发 JSON-RPC。
//!
//! 覆盖单元测试碰不到的部分：消息分帧（每行一条）、通知不回复、解析错误、
//! EOF 正常退出。

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use serde_json::{json, Value};

struct Session {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
}

impl Session {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_handwrite-sim-mcp"))
            .args(["--allow-read", ".", "--allow-write", ".", "--timeout-secs", "60"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("启动 MCP 服务失败");
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, reader }
    }

    fn send(&mut self, value: &Value) {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn send_raw(&mut self, raw: &str) {
        writeln!(self.stdin, "{raw}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        assert!(!line.trim().is_empty(), "服务没有回复就退出了");
        serde_json::from_str(&line).unwrap()
    }

    fn close(mut self) -> std::process::ExitStatus {
        drop(self.stdin);
        self.child.wait().unwrap()
    }
}

#[test]
fn stdio_session_end_to_end() {
    let mut s = Session::start();

    // initialize
    s.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}
    }));
    let resp = s.recv();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(resp["result"]["serverInfo"]["name"], "handwrite-sim");

    // 通知不回复：发通知后紧跟 ping，读到的必须是 ping 的回复
    s.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    s.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
    let resp = s.recv();
    assert_eq!(resp["id"], 2);

    // 非法 JSON → -32700
    s.send_raw("this is not json");
    let resp = s.recv();
    assert_eq!(resp["error"]["code"], -32700);

    // tools/list
    s.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
    let resp = s.recv();
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "render_preview"));

    // tools/call
    s.send(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "capabilities", "arguments": {}}
    }));
    let resp = s.recv();
    assert_eq!(resp["result"]["isError"], false);

    // 未知方法
    s.send(&json!({"jsonrpc": "2.0", "id": 5, "method": "nope"}));
    let resp = s.recv();
    assert_eq!(resp["error"]["code"], -32601);

    // EOF → 正常退出
    let status = s.close();
    assert!(status.success(), "{status:?}");
}

/// 启动参数错误时退出码 2；`-h` 打印帮助并退出 0。
#[test]
fn startup_errors_and_help() {
    let bad = Command::new(env!("CARGO_BIN_EXE_handwrite-sim-mcp"))
        .arg("--nope")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("未知选项"));

    let help = Command::new(env!("CARGO_BIN_EXE_handwrite-sim-mcp"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--allow-read"));
}
