//! 集成测试：验证 MCP 请求路径对畸形输入与危险字典访问的无 panic 行为。
//!
//! 与 crate 根保持一致，禁止 `unwrap` / `expect` / `panic!` / 索引操作。

#![forbid(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use h7tool_mcp::advanced;
use h7tool_mcp::error::BridgeError;
use h7tool_mcp::firmware;
use h7tool_mcp::json_util::{
    bounded_integer, has_key, optional_field, parse_address, unsigned_argument,
};
use h7tool_mcp::protocol::{
    parse_channel_response, parse_memory_output, ChannelStreamDecoder, PrintFrameAssembler,
};
use h7tool_mcp::schemas::tool_definitions;
use h7tool_mcp::selftest::run_self_tests;
use h7tool_mcp::server::{dispatch_request, H7ToolMcpServer};
use serde_json::{json, Value};
use std::path::PathBuf;

fn ensure(condition: bool, message: &str) -> Result<(), BridgeError> {
    if condition {
        Ok(())
    } else {
        Err(BridgeError::new(message))
    }
}

/// 所有内置回归用例应通过。
#[test]
fn self_test_passes() -> Result<(), BridgeError> {
    run_self_tests()
}

/// 缺键、错误类型、超大整数和布尔整数都必须返回错误而非 panic。
#[test]
fn malformed_arguments_never_panic() -> Result<(), BridgeError> {
    let empty = json!({});
    ensure(
        parse_address(&json!("0x100000000")).is_err(),
        "32-bit address overflow accepted",
    )?;
    ensure(
        parse_address(&json!(123)).is_err(),
        "Non-string address accepted",
    )?;
    ensure(
        bounded_integer(&json!({ "count": true }), "count", 1, 1, 60).is_err(),
        "Boolean integer accepted",
    )?;
    ensure(
        bounded_integer(&json!({ "count": 4294967296i64 }), "count", 1, 1, 60).is_err(),
        "Out-of-i32 integer accepted",
    )?;
    ensure(
        unsigned_argument(&json!("0xFFFFFFFFFFFFFFFFFFFF"), u32::MAX).is_err(),
        "Overflowing hex accepted",
    )?;
    ensure(
        optional_field(&json!([]), "adapter").is_err() && !has_key(&empty, "adapter"),
        "Unexpected object state",
    )?;
    ensure(
        parse_memory_output("read=1\ndata[100]=AA", 0, 1).is_err(),
        "Memory gap accepted",
    )?;
    ensure(
        parse_memory_output("read=1\ndata[0]=GG", 0, 1).is_err(),
        "Invalid hex accepted",
    )?;
    ensure(
        advanced::transaction_request("nonexistent_tool", &empty, 8000).is_err(),
        "Unknown transaction accepted",
    )?;
    let mut assembler = PrintFrameAssembler::new();
    ensure(
        assembler.append(&[]).is_ok() && !assembler.pending(),
        "Empty report should be ignored",
    )?;
    ensure(
        assembler
            .append(&[1, 0x61, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF])
            .is_err(),
        "32-bit oversized print length accepted",
    )?;
    // function 0x66 通道帧解析与流重组面对任意畸形输入都不得 panic。
    let mut decoder = ChannelStreamDecoder::new();
    ensure(
        parse_channel_response(&[]).is_err()
            && parse_channel_response(&[1, 0x66]).is_err()
            && parse_channel_response(&[
                1, 0x66, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0,
            ])
            .is_err(),
        "Malformed channel response accepted",
    )?;
    let garbage_inputs: [&[u8]; 6] = [
        &[0xc8],
        &[0xc8, 0, 0, 0, 0, 0],
        &[0xc8, 1, 2, 3, 4, 5, 1, 0x66],
        &[1, 0x66, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF],
        &[1, 0x61, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF],
        &[0; 16],
    ];
    for garbage in garbage_inputs {
        let _ = decoder.push(garbage);
    }
    ensure(!decoder.pending(), "Garbage stream buffer not cleared")?;
    for (arguments, label) in [
        (json!([]), "Array channel arguments accepted"),
        (json!({ "channel": "0x0" }), "String channel accepted"),
        (json!({ "channel": -1 }), "Negative channel accepted"),
        (json!({ "channel": 70000 }), "Overflowing channel accepted"),
        (
            json!({ "channel": 0, "length": -1 }),
            "Negative channel length accepted",
        ),
        (
            json!({ "channel": 0, "body_hex": "0" }),
            "Odd channel hex accepted",
        ),
    ] {
        ensure(firmware::channel_plan(&arguments, 8000).is_err(), label)?;
    }
    Ok(())
}

/// JSON-RPC 请求路径对任意畸形对象均返回应答或静默通知，不触发 panic。
#[test]
fn json_rpc_dispatch_never_panics() -> Result<(), BridgeError> {
    let server = H7ToolMcpServer::new(json!({}), PathBuf::new())?;
    let probes: Vec<Value> = vec![
        json!(null),
        json!([]),
        json!("text"),
        json!(42),
        json!({}),
        json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": {}, "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call" }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": 5 } }),
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "bridge_status", "arguments": [] }
        }),
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "tools/list", "arguments": {} }
        }),
    ];
    for probe in probes {
        let response = dispatch_request(&server, &probe);
        ensure(
            response
                .as_ref()
                .and_then(|r| r.get("jsonrpc"))
                .and_then(Value::as_str)
                == Some("2.0"),
            "Malformed request did not produce JSON-RPC response",
        )?;
    }
    ensure(tool_definitions()?.len() == 14, "Expected 14 tools")?;
    ensure(
        dispatch_request(
            &server,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .is_none(),
        "Notification must not produce a response",
    )?;
    Ok(())
}

/// 真实 MCP 子进程面对非法 JSON 与 Content-Length 帧应稳定输出且不崩溃。
#[test]
fn stdio_framing_error_is_reported() -> Result<(), BridgeError> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new(env!("CARGO_BIN_EXE_h7tool_mcp"))
        .arg("--config")
        .arg("config.json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| BridgeError::new("Cannot open child stdin"))?;
    stdin.write_all(b"{invalid\n")?;
    let body = r#"{"jsonrpc":"2.0","id":"中文帧","method":"ping"}"#.as_bytes();
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
    stdin.write_all(body)?;
    drop(stdin);
    let output = child.wait_with_output()?;
    ensure(output.status.success(), "MCP server exited abnormally")?;
    ensure(output.stderr.is_empty(), "Unexpected stderr output")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text
        .lines()
        .filter(|line| !line.starts_with("Content-Length:") && !line.trim().is_empty());
    let parse_error: Value = serde_json::from_str(
        lines
            .next()
            .ok_or_else(|| BridgeError::new("Missing parse error response"))?,
    )?;
    ensure(
        parse_error.get("error").and_then(|err| err.get("code")) == Some(&json!(-32700)),
        "Malformed JSON did not produce -32700",
    )?;
    let framed: Value = serde_json::from_str(
        lines
            .next()
            .ok_or_else(|| BridgeError::new("Missing framed response"))?,
    )?;
    ensure(
        framed.get("id") == Some(&json!("中文帧")),
        "Framed UTF-8 request id was not preserved",
    )?;
    Ok(())
}
