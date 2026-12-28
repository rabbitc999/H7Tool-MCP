//! H7-TOOL MCP 可执行入口。
//!
//! 不指定动作时进入 MCP stdio 服务；`--self-test` 不加载配置、不接触硬件。
//! 所有配置、参数与协议错误都以 stderr 上的 JSON 输出，并以状态码 2 退出。
//! 与库 crate 相同，二进制入口同样禁止 `unwrap`、`expect`、`panic!` 与索引。

#![forbid(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#![deny(unsafe_code)]

use h7tool_mcp::error::{BridgeError, Result};
use h7tool_mcp::hid::HidTransport;
use h7tool_mcp::selftest::run_self_tests;
use h7tool_mcp::server::{serve_stdio, H7ToolMcpServer};
use serde_json::{json, Value};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

/// 将结果序列化为缩进 JSON 文本；`Value` 序列化本身不会失败。
fn pretty_json(value: &Value) -> Result<String> {
    serde_json::to_string_pretty(value).map_err(BridgeError::from)
}

/// 读取下一个命令行参数；缺失或非 UTF-8 时返回可预期错误而非 panic。
///
/// # Arguments
/// `args` - 已跳过程序名的命令行迭代器。
///
/// # Errors
/// 缺少参数值或参数不是合法 UTF-8 时返回 `BridgeError`。
fn next_argument(args: &mut impl Iterator<Item = OsString>) -> Result<String> {
    let raw = args
        .next()
        .ok_or_else(|| BridgeError::new("Missing option value"))?;
    raw.to_str()
        .map(str::to_owned)
        .ok_or_else(|| BridgeError::new("Command-line arguments must be UTF-8"))
}

/// 解析命令行，加载配置并启动 CLI 动作或 MCP stdio 服务。
///
/// # Errors
/// 命令行参数非法、配置文件缺失或不可解析、工具调用/硬件通信失败时返回 `BridgeError`。
fn run() -> Result<u8> {
    // 第 1 段：解析命令行。默认配置与可执行文件同目录；客户端应显式传入 --config。
    let executable = env::current_exe()?;
    let mut config_path = executable
        .parent()
        .ok_or_else(|| BridgeError::new("Cannot locate executable directory"))?
        .join("config.json");
    let mut explicit_config = false;
    let mut action = String::new();
    let mut tool = String::new();
    let mut arguments_text = "{}".to_owned();
    let mut lua_path = String::new();

    let mut args_iter = env::args_os();
    let _program = args_iter.next();
    // 只接受本文档列出的长选项；未知选项立即失败而不是静默忽略。
    while let Some(raw_argument) = args_iter.next() {
        let option = raw_argument
            .to_str()
            .ok_or_else(|| BridgeError::new("Command-line arguments must be UTF-8"))?
            .to_owned();
        if option == "--config" {
            config_path = PathBuf::from(next_argument(&mut args_iter)?);
            explicit_config = true;
        } else if option == "--lua-file" {
            action = option;
            lua_path = next_argument(&mut args_iter)?;
        } else if option == "--call" {
            action = option;
            tool = next_argument(&mut args_iter)?;
        } else if option == "--arguments" {
            arguments_text = next_argument(&mut args_iter)?;
        } else if matches!(
            option.as_str(),
            "--list-hid-devices" | "--probe-h7tool" | "--target-probe" | "--self-test"
        ) {
            action = option;
        } else if option == "--help" {
            println!(
                "h7tool_mcp [--config PATH] [--list-hid-devices | --probe-h7tool | \
                 --target-probe | --call TOOL --arguments JSON | --lua-file PATH | --self-test]\n\
                 Without an action: MCP stdio server (JSON lines or Content-Length)."
            );
            return Ok(0);
        } else {
            return Err(BridgeError::new(format!(
                "Unknown/incomplete option: {option}"
            )));
        }
    }

    // 第 2 段：--self-test 不加载配置、不接触硬件，直接运行内置回归。
    if action == "--self-test" {
        run_self_tests()?;
        println!(
            "{{\"ok\":true,\"checks\":\"CRC, initialize, notifications, tool list, errors, \
             memory parser, advanced buses, RTT, function 0x66 channels and V2.34 Lua parsers\"}}"
        );
        return Ok(0);
    }

    // 第 3 段：加载配置并创建服务实例；显式指定的配置必须存在。
    if explicit_config && !config_path.exists() {
        return Err(BridgeError::new(format!(
            "Config file does not exist: {}",
            config_path.to_string_lossy()
        )));
    }
    let config: Value = if config_path.exists() {
        let text = fs::read_to_string(&config_path)?;
        serde_json::from_str(&text)?
    } else {
        json!({})
    };
    let server = H7ToolMcpServer::new(config.clone(), config_path)?;

    // 第 4 段：按动作执行只读枚举、单工具调用或 Lua 调试；结果统一打印为缩进 JSON。
    if action == "--list-hid-devices" {
        println!(
            "{}",
            pretty_json(&h7tool_mcp::hid::hid_device_list(&config)?)?
        );
    } else if action == "--probe-h7tool" {
        println!(
            "{}",
            pretty_json(&server.call_tool("tool_status", &json!({}))?)?
        );
    } else if action == "--target-probe" {
        println!(
            "{}",
            pretty_json(&server.call_tool("target_probe", &json!({}))?)?
        );
    } else if action == "--lua-file" {
        // 本地显式 CLI 调试入口，不作为自动发现的 MCP 工具暴露。
        // Lua 可能修改目标状态，因此不在读取文件时隐式执行，也不代替调用者的授权判断。
        let script_bytes = fs::read(PathBuf::from(&lua_path))?;
        if script_bytes.is_empty() || script_bytes.len() > 1005 {
            return Err(BridgeError::new("Lua file must contain 1..1005 bytes"));
        }
        if script_bytes.contains(&0) {
            return Err(BridgeError::new("Lua file contains NUL"));
        }
        let script = String::from_utf8(script_bytes)
            .map_err(|_| BridgeError::new("Lua file must be valid UTF-8"))?;
        let transport = HidTransport::new(&config)?;
        let raw = transport.run_lua_script(&script, "H7_TEST_BEGIN", "H7_TEST_END", 0)?;
        println!(
            "{}",
            pretty_json(&json!({ "raw": raw, "script": lua_path }))?
        );
    } else if action == "--call" {
        let arguments: Value = serde_json::from_str(&arguments_text)?;
        println!("{}", pretty_json(&server.call_tool(&tool, &arguments)?)?);
    } else {
        // 第 5 段：无动作时阻塞运行 MCP stdio 循环，直到 stdin 结束。
        serve_stdio(&server)?;
    }
    Ok(0)
}

/// 程序入口：将 `run` 返回的错误序列化为 stderr JSON，并以状态码 2 退出。
fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            // 序列化失败时退回固定字符串，保证错误路径本身也不会 panic。
            let payload = pretty_json(&json!({ "error": error.message() }))
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".to_owned());
            eprintln!("{payload}");
            ExitCode::from(2)
        }
    }
}
