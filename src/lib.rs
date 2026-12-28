//! H7-TOOL MCP 服务的 Rust 实现。
//!
//! 数据路径为 `JSON-RPC -> server -> HidTransport -> function 0x03 / 0x64 / 0x61 / 0x66`。
//! 兼容既有 C++ 版本的外部协议（stdio 逐行与 `Content-Length` 帧、CLI 选项、
//! Lua 诊断输出格式与 RTT 消费语义），并针对固件 V2.34 新增 14 个 MCP 工具中的
//! `device_info`、`swd_status` 与 function 0x66 `channel_transact`。
//!
//! # 安全约束
//!
//! 整个 crate（尤其是 MCP 请求路径）禁止 `unwrap`、`expect`、`panic!` 以及
//! 任何可能越界或键缺失的切片/字典索引；所有外部输入都经由 `Result` 校验。
//! 仅 Windows HID FFI 模块内使用受控的 `unsafe` 块。
//!
//! 上述约束由以下 Cargo/clippy 组合强制检查。
//!
//! ```text
//! cargo clippy --all-targets -- -D warnings
//! ```
//!
//! 其中 `clippy::unwrap_used` / `expect_used` / `panic` / `indexing_slicing`
//! 为 `forbid`（不可局部关闭），`missing_docs` 为 `deny`，保证所有公开 API
//! 都带有文档注释。

#![forbid(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#![deny(unsafe_code, missing_docs)]

/// UART / CAN / I2C / SPI 事务与 SEGGER RTT 参数校验、执行和结果解析。
pub mod advanced;
/// 预期参数错误或硬件/协议错误，映射为 MCP `isError=true`。
pub mod error;
/// 固件 V2.34 只读 Lua API（device_info / swd_status）与 function 0x66 通道事务。
pub mod firmware;
/// Windows SetupAPI/HID 传输层；非 Windows 平台提供返回错误的占位实现。
#[cfg(windows)]
pub mod hid;
/// 非 Windows 平台的 HID 占位实现。
#[cfg(not(windows))]
#[path = "hid_stub.rs"]
pub mod hid;
/// 面向 JSON 值的无 panic 参数读取与范围校验。
pub mod json_util;
/// 编译时嵌入的 Lua 固件诊断模板。
pub mod lua_templates;
/// 协议帧编解码、CRC、Lua 诊断文本解析与内存输出解析。
pub mod protocol;
/// 14 个 MCP 工具的 JSON Schema 定义。
pub mod schemas;
/// 不接触硬件的内置回归测试。
pub mod selftest;
/// MCP JSON-RPC 分派、stdio 帧循环与工具服务。
pub mod server;

pub use error::{BridgeError, Result};
