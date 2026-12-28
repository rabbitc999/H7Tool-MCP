//! MCP 工具的 JSON Schema 定义。
//!
//! 9 个核心/固件 V2.34 工具在本文件构造，5 个高级总线工具来自编译时嵌入的
//! `advancedtools.json`；外部工具名与参数名保持与 Python/C++ 版本兼容。
//! 类型与范围校验仍在执行路径实施，不能只依赖客户端 schema。

use crate::error::{BridgeError, Result};
use serde_json::{json, Value};

// ---- 核心工具 schema 与内嵌高级工具 schema 合并 ----

/// 将核心工具定义与高级工具定义合并为 14 项数组。
///
/// # Errors
/// 内嵌的 `advancedtools.json` 无法解析或不是数组时返回 `BridgeError`。
pub fn tool_definitions() -> Result<Vec<Value>> {
    let mut list = vec![
        json!({
            "name": "bridge_status",
            "description": "Enumerate native Windows HID devices and show bridge configuration",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "tool_status",
            "description": "Read H7-TOOL identity, firmware version and measurements via Modbus function 03",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "tool_registers",
            "description": "Read 1..60 tool holding registers",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string", "pattern": "^0x[0-9A-Fa-f]{1,4}$" },
                    "count": { "type": "integer", "minimum": 1, "maximum": 60 }
                },
                "required": ["address", "count"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "read_memory",
            "description": "Read bounded target memory using pg_read_mem; pg_init may initialize the debug interface",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string", "pattern": "^0x[0-9A-Fa-f]{1,8}$" },
                    "length": { "type": "integer", "minimum": 1 }
                },
                "required": ["address", "length"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "target_probe",
            "description": "Probe configured target addresses; defaults assume STM32H7. Initializes the debug interface",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "target_identity",
            "description": "Read configured target IDCODE, CPUID and UID (STM32H7 by default)",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_info",
            "description": "Read H7-TOOL hardware info, TVCC voltage, 10 analog channels and 10 ADC channels via firmware V2.34 read-only Lua APIs (get_hard_info/get_tvcc/read_analog/read_adc)",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "swd_status",
            "description": "Read-only SWD DAP status via swd_CheckDAP and pg_swd RDP/RAP register reads. Never writes DP/AP registers, resets the target or starts flashing",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "channel_transact",
            "description": "Send one firmware 2.34 function 0x66 data-channel request and return the matching response frame. Framing is derived from static analysis of PC 2.3.4; channel side effects are not verified on hardware, so use dry_run first",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 65535,
                        "description": "Channel id: 0/1 flash data, 2/3/6/7/8 upload, 0x100-0x102/0x201/0x203/0x204/0x210/0x211 programmer read-back, 0x200/0x202 control, 0x300 DAP console exchange"
                    },
                    "field_a": {
                        "type": "string",
                        "pattern": "^0x[0-9A-Fa-f]{1,8}$",
                        "default": "0x0",
                        "description": "Host buffer cookie (fieldA) echoed back by firmware; firmware never dereferences it"
                    },
                    "length": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 16368,
                        "description": "Inline body size for upload/DAP channels (must equal body bytes), or declared read length for download/control channels"
                    },
                    "body_text": {
                        "type": "string",
                        "description": "Inline UTF-8 body for channels 2/3/0x212/0x213/0x300. Do not combine with body_hex"
                    },
                    "body_hex": {
                        "type": "string",
                        "description": "Inline hex body for channels 2/3/0x212/0x213/0x300. Do not combine with body_text"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "default": 8000
                    },
                    "dry_run": {
                        "type": "boolean",
                        "default": false,
                        "description": "Validate and return the encoded request frame without opening the hardware"
                    }
                },
                "required": ["channel"],
                "additionalProperties": false
            }
        }),
    ];

    let advanced: Value = serde_json::from_str(include_str!("../advancedtools.json"))?;
    let advanced_array = advanced
        .as_array()
        .ok_or_else(|| BridgeError::new("advancedtools.json must contain an array"))?;
    list.extend(advanced_array.iter().cloned());
    Ok(list)
}
