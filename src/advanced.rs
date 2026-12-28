//! UART / CAN / I2C / SPI 事务与 SEGGER RTT 的纯逻辑实现。
//!
//! 本模块负责参数校验、Lua 脚本生成、固件诊断文本解析和 RTT 环形缓冲计算，
//! 硬件传输通过 `Fn` 回调注入，因此可在不连接设备时完成全部回归测试。
//! 外部 JSON 键名与 Lua 固件函数名沿用原 Python/C++ 版本的 snake_case。

use crate::error::{BridgeError, Result};
use crate::json_util::{
    as_object, boolean_argument, bounded_integer, has_key, optional_field, optional_section,
    parse_address, string_argument, unsigned_argument,
};
use crate::lua_templates;
use crate::protocol::{format_hex, format_hex_padded, trim_text, HID_PAYLOAD_SIZE};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// 0x64 上传帧开销由 16 字节帧头、1 字节终止 NUL 与 2 字节 CRC 组成。
const LUA_FRAME_OVERHEAD: usize = 19;

/// 已校验的 Lua 请求；脚本始终包含成对输出标记。
#[derive(Debug, Clone)]
pub struct LuaRequest {
    /// 可直接通过 function 0x64 上传的 ASCII 脚本。
    pub script: String,
    /// 起始诊断标记。
    pub begin_marker: String,
    /// 结束诊断标记。
    pub end_marker: String,
    /// 结果中展示的脚本标签（例如 `generated/uart_transact.lua`）。
    pub script_label: String,
    /// 脚本执行时间预算（毫秒），不是 UART 单次接收等待时间。
    pub timeout_ms: i32,
}

/// 同步执行诊断脚本并返回原始 UTF-8 输出；失败必须返回 `BridgeError`。
pub type LuaRunner<'a> = dyn Fn(&LuaRequest) -> Result<String> + 'a;
/// 精确读取指定目标地址；返回字节数必须等于请求长度。
pub type MemoryReader<'a> = dyn Fn(u32, i32) -> Result<Vec<u8>> + 'a;

// ---- 字节串解析、Lua 转义与模板渲染 ----

/// 严格解析字节串；接受连续十六进制及空白分隔形式。
///
/// 不静默剔除任意字符，避免用户输入错误被转换为另一条硬件命令。
pub fn parse_hex_bytes(text: &str) -> Result<Vec<u8>> {
    let mut digits = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_ascii_whitespace() {
            continue;
        }
        if !character.is_ascii_hexdigit() {
            return Err(BridgeError::new(
                "Payload contains non-hexadecimal character",
            ));
        }
        digits.push(character);
    }
    if !digits.len().is_multiple_of(2) {
        return Err(BridgeError::new(
            "Hex payload requires an even number of digits",
        ));
    }
    let mut bytes = Vec::with_capacity(digits.len() / 2);
    let mut chars = digits.chars().peekable();
    while let Some(high) = chars.next() {
        let low = chars
            .next()
            .ok_or_else(|| BridgeError::new("Hex payload requires an even number of digits"))?;
        let mut pair = [0u8; 2];
        pair[0] = high as u8;
        pair[1] = low as u8;
        let pair_text = std::str::from_utf8(&pair)
            .map_err(|_| BridgeError::new("Payload contains non-hexadecimal character"))?;
        bytes.push(u8::from_str_radix(pair_text, 16)?);
    }
    Ok(bytes)
}

/// 将字节输出为大写、空格分隔的十六进制字符串。
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut parts = Vec::with_capacity(bytes.len());
    for byte in bytes {
        parts.push(format!("{byte:02X}"));
    }
    parts.join(" ")
}

/// 将任意字节转换为可安全序列化的 UTF-8 文本。
///
/// 无效编码以 U+FFFD 替换；精确字节仍由 `*_hex` / `*_bytes` 字段保留。
pub fn decoded_utf8_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 从互斥的 text/hex 参数获得发送字节，并限制 UTF-8 编码后的实际字节数。
pub fn payload_bytes(
    arguments: &Value,
    text_key: &str,
    hex_key: &str,
    maximum_bytes: usize,
) -> Result<Vec<u8>> {
    let text = string_argument(arguments, text_key)?;
    let hex_text = string_argument(arguments, hex_key)?;
    if !text.is_empty() && !hex_text.is_empty() {
        return Err(BridgeError::new("Provide only one text/hex payload"));
    }
    let bytes = if hex_text.is_empty() {
        text.into_bytes()
    } else {
        parse_hex_bytes(&hex_text)?
    };
    if bytes.len() > maximum_bytes {
        return Err(BridgeError::new(format!(
            "Payload exceeds {maximum_bytes} bytes"
        )));
    }
    Ok(bytes)
}

/// 将任意字节转义成 ASCII Lua 字符串字面量。
///
/// 非打印字节采用固定三位十进制转义，避免后续数字被拼入转义值，
/// 从而防止用户内容注入 Lua 语句。
pub fn lua_string_literal(bytes: &[u8]) -> String {
    let mut text = String::from("\"");
    for &byte in bytes {
        if byte == b'"' || byte == b'\\' {
            text.push('\\');
            text.push(byte as char);
        } else if (32..=126).contains(&byte) {
            text.push(byte as char);
        } else {
            text.push('\\');
            text.push(char::from(b'0' + byte / 100));
            text.push(char::from(b'0' + (byte / 10) % 10));
            text.push(char::from(b'0' + byte % 10));
        }
    }
    text.push('"');
    text
}

/// 单次扫描替换编译时 Lua 模板，并移除每行首尾缩进。
///
/// 不重复扫描插入值，用户负载中的 `${...}` 保持原样。
pub fn render_template(source: &str, values: &BTreeMap<String, String>) -> Result<String> {
    let mut rendered = String::with_capacity(source.len());
    let mut offset = 0usize;
    while let Some(rest) = source.get(offset..) {
        if rest.is_empty() {
            break;
        }
        if let Some(after_marker) = rest.strip_prefix("${") {
            let end_offset = after_marker
                .find('}')
                .ok_or_else(|| BridgeError::new("Unterminated Lua template placeholder"))?;
            let key = after_marker
                .get(..end_offset)
                .ok_or_else(|| BridgeError::new("Invalid Lua template placeholder"))?;
            let replacement = values
                .get(key)
                .ok_or_else(|| BridgeError::new(format!("Missing Lua template value: {key}")))?;
            rendered.push_str(replacement);
            offset += 2 + end_offset + 1;
        } else {
            let ch = rest
                .chars()
                .next()
                .ok_or_else(|| BridgeError::new("Invalid Lua template offset"))?;
            rendered.push(ch);
            offset += ch.len_utf8();
        }
    }
    // 只去掉行首尾空白，不合并语句、不修改字符串内部的空白。
    let mut script = String::new();
    for line in rendered.lines() {
        let compact = trim_text(line);
        if !compact.is_empty() {
            script.push_str(compact);
            script.push('\n');
        }
    }
    Ok(script)
}

/// 检查单报告 Lua 限制和执行预算，必须在打开 HID 前调用。
///
/// 固件分段上传未经验证，本实现遵守单报告限制，绝不静默截断负载。
pub fn validate_lua_request(request: &LuaRequest) -> Result<()> {
    let total = request.script.len() + LUA_FRAME_OVERHEAD;
    if total > HID_PAYLOAD_SIZE {
        return Err(BridgeError::new(format!(
            "Generated Lua needs {total} bytes; HID payload limit is 1024. Shorten payload/search ranges."
        )));
    }
    if !(100..=60000).contains(&request.timeout_ms) {
        return Err(BridgeError::new(
            "Lua execution budget must be 100..60000 ms; reduce count/interval",
        ));
    }
    if !request.script.contains(&request.begin_marker)
        || !request.script.contains(&request.end_marker)
    {
        return Err(BridgeError::new("Lua template diagnostic markers missing"));
    }
    Ok(())
}

// ---- UART / CAN / I2C / SPI 事务请求生成 ----

/// 校验并构造 UART、CAN、I2C 或 SPI 单次事务。
///
/// # Arguments
/// `tool_name` - MCP 工具名（外部名称保持 snake_case）。
/// `arguments` - MCP 参数对象。
/// `base_timeout_ms` - `adapter.timeout_ms` 提供的缺省执行预算。
///
/// # Errors
/// 参数非法、生成帧过长或事务预计执行时间超过 60 秒时返回 `BridgeError`。
pub fn transaction_request(
    tool_name: &str,
    arguments: &Value,
    base_timeout_ms: i32,
) -> Result<LuaRequest> {
    as_object(arguments)?;
    let mut request = LuaRequest {
        script: String::new(),
        begin_marker: String::new(),
        end_marker: String::new(),
        script_label: String::new(),
        timeout_ms: base_timeout_ms,
    };
    let mut values: BTreeMap<String, String> = BTreeMap::new();

    // 读取整数并同时写入模板替换表，保证所有数值都经过闭区间校验。
    let integer = |values: &mut BTreeMap<String, String>,
                   key: &str,
                   default_value: i32,
                   minimum: i32,
                   maximum: i32|
     -> Result<i32> {
        let value = bounded_integer(arguments, key, default_value, minimum, maximum)?;
        values.insert(key.to_owned(), value.to_string());
        Ok(value)
    };

    let source: &str;
    if tool_name == "uart_transact" {
        integer(&mut values, "channel", 1, 1, 8)?;
        integer(&mut values, "baudrate", 115200, 1200, 3_000_000)?;
        integer(&mut values, "parity", 0, 0, 2)?;
        integer(&mut values, "data_bits", 8, 7, 8)?;
        integer(&mut values, "stop_bits", 1, 1, 2)?;
        integer(&mut values, "rx_length", 256, 0, 1024)?;
        let receive_timeout = integer(&mut values, "timeout_ms", 500, 1, 10000)?;
        request.timeout_ms = std::cmp::max(base_timeout_ms, receive_timeout + 1500);
        values.insert(
            "tx_literal".to_owned(),
            lua_string_literal(&payload_bytes(arguments, "send_text", "send_hex", 512)?),
        );
        source = lua_templates::UART_TRANSACTION;
        request.begin_marker = "H7TOOL_UART_BEGIN".to_owned();
        request.end_marker = "H7TOOL_UART_END".to_owned();
    } else if tool_name == "can_transact" {
        let mode = integer(&mut values, "mode", 0, 0, 2)?;
        integer(&mut values, "fifo_len", 8, 0, 64)?;
        let bitrate = integer(&mut values, "bitrate", 500000, 1000, 8_000_000)?;
        integer(&mut values, "data_bitrate", bitrate, 1000, 8_000_000)?;
        let extended = boolean_argument(arguments, "extended", false)?;
        let remote = boolean_argument(arguments, "remote", false)?;
        let default_id = Value::String("0x321".to_owned());
        let frame_id = unsigned_argument(
            optional_field(arguments, "frame_id")?.unwrap_or(&default_id),
            if extended { 0x1FFF_FFFF } else { 0x7FF },
        )?;
        values.insert("frame_id".to_owned(), format!("{frame_id:X}"));
        values.insert(
            "extended".to_owned(),
            if extended { "1" } else { "0" }.to_owned(),
        );
        values.insert(
            "remote".to_owned(),
            if remote { "1" } else { "0" }.to_owned(),
        );
        let count = integer(&mut values, "count", 1, 1, 100)?;
        let interval = integer(&mut values, "interval_ms", 0, 0, 10000)?;
        let duration = i64::from(count - 1) * i64::from(interval) + 1500;
        if duration > 60000 {
            return Err(BridgeError::new(
                "CAN count/interval exceeds 60-second execution budget",
            ));
        }
        request.timeout_ms = std::cmp::max(base_timeout_ms, duration as i32);
        let bytes = payload_bytes(
            arguments,
            "data_text",
            "data_hex",
            if mode == 2 { 64 } else { 8 },
        )?;
        if remote && !bytes.is_empty() {
            return Err(BridgeError::new(
                "Remote CAN frame cannot contain a data payload",
            ));
        }
        if mode == 2 && remote {
            return Err(BridgeError::new("CAN-FD does not support remote frames"));
        }
        values.insert("tx_literal".to_owned(), lua_string_literal(&bytes));
        values.insert("tx_hex".to_owned(), bytes_to_hex(&bytes));
        source = lua_templates::CAN_TRANSACTION;
        request.begin_marker = "H7TOOL_CAN_BEGIN".to_owned();
        request.end_marker = "H7TOOL_CAN_END".to_owned();
    } else if tool_name == "i2c_transact" {
        integer(&mut values, "clock_hz", 100000, 1000, 1_000_000)?;
        let default_address = Value::String("0x50".to_owned());
        let bus_address = unsigned_argument(
            optional_field(arguments, "address")?.unwrap_or(&default_address),
            0x7F,
        )?;
        values.insert("address".to_owned(), format!("{bus_address:02X}"));
        let read_length = integer(&mut values, "read_length", 0, 0, 256)?;
        let bytes = payload_bytes(arguments, "write_text", "write_hex", 256)?;
        let scan = boolean_argument(arguments, "scan", false)?;
        if scan && (!bytes.is_empty() || read_length != 0) {
            return Err(BridgeError::new(
                "I2C scan cannot be combined with write/read payload",
            ));
        }
        values.insert("write_literal".to_owned(), lua_string_literal(&bytes));
        source = if scan {
            lua_templates::I2C_SCAN
        } else {
            lua_templates::I2C_TRANSACTION
        };
        request.begin_marker = "H7TOOL_I2C_BEGIN".to_owned();
        request.end_marker = "H7TOOL_I2C_END".to_owned();
    } else if tool_name == "spi_transact" {
        integer(&mut values, "freq_id", 0, 0, 7)?;
        integer(&mut values, "phase", 0, 0, 1)?;
        integer(&mut values, "polarity", 0, 0, 1)?;
        integer(&mut values, "cs", 0, 0, 1)?;
        integer(&mut values, "read_length", 0, 0, 256)?;
        let delay_us = integer(&mut values, "delay_us", 0, 0, 1_000_000)?;
        request.timeout_ms = std::cmp::max(base_timeout_ms, delay_us / 1000 + 1500);
        let bytes = payload_bytes(arguments, "write_text", "write_hex", 256)?;
        values.insert("write_literal".to_owned(), lua_string_literal(&bytes));
        values.insert("tx_hex".to_owned(), bytes_to_hex(&bytes));
        source = lua_templates::SPI_TRANSACTION;
        request.begin_marker = "H7TOOL_SPI_BEGIN".to_owned();
        request.end_marker = "H7TOOL_SPI_END".to_owned();
    } else {
        return Err(BridgeError::new(format!(
            "Unsupported transaction: {tool_name}"
        )));
    }

    request.script_label = format!("generated/{tool_name}.lua");
    request.script = render_template(source, &values)?;
    validate_lua_request(&request)?;
    Ok(request)
}

/// 解析固件输出中的整数（兼容 `1.0`）及 `0x` 数字；非数值保持字符串。
pub fn parse_lua_number(text: &str) -> Value {
    if let Some(hex_digits) = text.strip_prefix("0x") {
        if !hex_digits.is_empty()
            && hex_digits.len() <= 8
            && hex_digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            if let Ok(number) = u32::from_str_radix(hex_digits, 16) {
                return json!(number);
            }
        }
    }
    let negative = text.starts_with('-');
    let stripped = text.strip_prefix('-').unwrap_or(text);
    let (digits, fraction) = match stripped.split_once('.') {
        Some((whole, fractional)) => (whole, Some(fractional)),
        None => (stripped, None),
    };
    let valid_decimal = !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && match fraction {
            None => true,
            Some(fraction) => !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0'),
        };
    if valid_decimal {
        // 固件常输出 1.0 / 3.0；与 C++ stoll 一致地取整数部分。
        let signed = if negative {
            format!("-{digits}")
        } else {
            digits.to_owned()
        };
        if let Ok(number) = signed.parse::<i64>() {
            return json!(number);
        }
    }
    json!(text)
}

/// 从诊断键中提取末尾合法标识符，兼容 `pg_init` 之类的输出前缀。
fn trailing_identifier(key: &str) -> String {
    let mut start = key.len();
    for (offset, ch) in key.char_indices().rev() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '[' || ch == ']' {
            start = offset;
        } else {
            break;
        }
    }
    let candidate = key.get(start..).unwrap_or("");
    let first_ok = candidate
        .chars()
        .next()
        .map(|ch| ch.is_ascii_alphabetic() || ch == '_')
        .unwrap_or(false);
    if first_ok {
        candidate.to_owned()
    } else {
        key.to_owned()
    }
}

/// 解析 `key=value` 诊断输出并识别 Lua/固件错误。
///
/// RX 文本由十六进制字节重建，避免换行、NUL、等号破坏文本行解析。
pub fn parse_diagnostic_fields(raw: &str) -> Result<Value> {
    let mut data: Map<String, Value> = Map::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut found_addresses: Vec<Value> = Vec::new();
    let mut ack_by_index: BTreeMap<i32, Value> = BTreeMap::new();

    for line in raw.lines() {
        let line = trim_text(line);
        let lower = line.to_ascii_lowercase();
        if lower.contains("parameter error")
            || lower.starts_with("error :")
            || lower.contains("[string ")
        {
            errors.push(json!(line));
        }
        let Some((before, after)) = line.split_once('=') else {
            continue;
        };
        let key = trailing_identifier(trim_text(before));
        let value = trim_text(after);

        if key == "found" && value.starts_with("0x") {
            let address = unsigned_argument(&Value::String(value.to_owned()), u32::MAX)?;
            found_addresses.push(json!(format_hex_padded(u64::from(address), 2)));
        } else if let Some(index_text) = key
            .strip_prefix("ack[")
            .and_then(|rest| rest.strip_suffix(']'))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        {
            let index: i32 = index_text
                .parse()
                .map_err(|_| BridgeError::new("Invalid ack index"))?;
            ack_by_index.insert(index, parse_lua_number(value));
        } else if key.ends_with("_hex") && matches!(key.as_str(), "rx_hex" | "tx_hex" | "rtt_hex") {
            let bytes = parse_hex_bytes(value)?;
            let prefix = key
                .strip_suffix("_hex")
                .ok_or_else(|| BridgeError::new("Invalid hex key"))?;
            data.insert(key.clone(), json!(bytes_to_hex(&bytes)));
            let byte_strings: Vec<Value> = bytes
                .iter()
                .map(|byte| json!(format!("{byte:02X}")))
                .collect();
            data.insert(format!("{prefix}_bytes"), json!(byte_strings));
            // 原始字节仍由 *_bytes 完整保留；文本字段使用 U+FFFD 替换无效 UTF-8。
            if prefix != "tx" {
                data.insert(format!("{prefix}_text"), json!(decoded_utf8_text(&bytes)));
            }
        } else if key != "rx_text" {
            data.insert(key, parse_lua_number(value));
        }
    }

    if !errors.is_empty() {
        data.insert("errors".to_owned(), json!(errors));
    }
    if !ack_by_index.is_empty() {
        let acks: Vec<Value> = ack_by_index.into_values().collect();
        data.insert("acks".to_owned(), json!(acks));
    }
    if !found_addresses.is_empty() {
        data.insert("found_addresses".to_owned(), json!(found_addresses));
    }
    Ok(Value::Object(data))
}

// ---- 诊断字段解析与事务结果封装 ----

/// 生成与 Python 返回形状兼容的事务结果，校验报告字节数和固件错误。
///
/// `result.data.ok` 表示接口报告成功，而非外部设备端到端确认。
/// CAN 发送计数只是固件 API 调用计数，不代表远端 ACK。
pub fn transaction_result(tool_name: &str, request: &LuaRequest, raw: &str) -> Result<Value> {
    let mut data = parse_diagnostic_fields(raw)?;
    let number_is_one = |key: &str| -> bool {
        data.get(key).and_then(Value::as_i64) == Some(1)
            || data.get(key).and_then(Value::as_u64) == Some(1)
    };
    let mut ok = !has_key(&data, "errors");
    if tool_name == "uart_transact" {
        ok = ok && number_is_one("configured") && has_key(&data, "rx_len");
    } else if tool_name == "can_transact" {
        ok = ok && number_is_one("opened") && has_key(&data, "tx_count");
    } else {
        ok = ok && number_is_one("initialized");
    }
    if tool_name == "i2c_transact" {
        if let Some(acks) = data.get("acks").and_then(Value::as_array) {
            for ack in acks {
                if ack.as_i64() != Some(0) && ack.as_u64() != Some(0) {
                    ok = false;
                }
            }
        }
    }
    let length_key = if tool_name == "uart_transact" {
        "rx_len"
    } else {
        "read_len"
    };
    if tool_name != "can_transact" && !has_key(&data, "scan_count") {
        match data.get(length_key).and_then(Value::as_i64) {
            Some(reported) => {
                if reported == 0 && !has_key(&data, "rx_bytes") {
                    if let Some(map) = data.as_object_mut() {
                        map.insert("rx_bytes".to_owned(), json!([]));
                        map.insert("rx_hex".to_owned(), json!(""));
                        map.insert("rx_text".to_owned(), json!(""));
                    }
                }
                let byte_count = data
                    .get("rx_bytes")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                ok = ok && has_key(&data, "rx_bytes") && reported == byte_count as i64;
            }
            None => ok = false,
        }
    }
    if let Some(map) = data.as_object_mut() {
        map.insert("ok".to_owned(), json!(ok));
    }
    Ok(json!({
        "transport": "h7tool_hid/function_64_lua + function_61_print_poll",
        "script": request.script_label,
        "result": {
            "raw": raw,
            "format": format!("h7tool_{tool_name}"),
            "data": data
        }
    }))
}

/// 已校验的 RTT 搜索与读取参数；`consume` 缺省为 false，普通读取不修改偏移。
#[derive(Debug, Clone)]
pub struct RttParameters {
    /// 已知的控制块地址。
    pub control_block_address: u32,
    /// 是否由调用方显式指定控制块地址。
    pub has_address: bool,
    /// 搜索范围列表 `(起始地址, 长度)`。
    pub ranges: Vec<(u32, u32)>,
    /// up-buffer 通道号（0..15）。
    pub channel: i32,
    /// 本次最多读取字节数（1..2048）。
    pub maximum_bytes: i32,
    /// 读取成功后是否提交新的 RdOff。
    pub consume: bool,
}

/// 校验 RTT 地址、范围、通道和读取大小。
///
/// 所有地址加长度在 `u64` 中检查，防止 32 位溢出。
pub fn rtt_parameters(arguments: &Value, config: &Value) -> Result<RttParameters> {
    let mut parameters = RttParameters {
        control_block_address: 0,
        has_address: false,
        ranges: Vec::new(),
        channel: bounded_integer(arguments, "channel", 0, 0, 15)?,
        maximum_bytes: bounded_integer(arguments, "max_bytes", 512, 1, 2048)?,
        consume: boolean_argument(arguments, "consume", false)?,
    };
    if let Some(address_value) = optional_field(arguments, "address")? {
        parameters.control_block_address = parse_address(address_value)?;
        parameters.has_address = true;
    }

    // 优先使用调用方 ranges，其次使用配置 rtt.ranges，最后退回默认 RAM 范围。
    let default_ranges = json!([
        { "address": "0x20000000", "length": 0x40000 },
        { "address": "0x24000000", "length": 0x80000 },
        { "address": "0x30000000", "length": 0x40000 }
    ]);
    let ranges = match optional_field(arguments, "ranges")? {
        Some(value) => value.clone(),
        None => match optional_field(config, "rtt")? {
            Some(rtt) => optional_field(rtt, "ranges")?
                .cloned()
                .unwrap_or_else(|| json!([])),
            None => json!([]),
        },
    };
    let ranges_array = ranges
        .as_array()
        .ok_or_else(|| BridgeError::new("RTT ranges must be an array"))?;
    let selected_ranges = if !parameters.has_address && ranges_array.is_empty() {
        default_ranges
            .as_array()
            .ok_or_else(|| BridgeError::new("Invalid default RTT ranges"))?
    } else {
        ranges_array
    };
    if selected_ranges.len() > 16 {
        return Err(BridgeError::new("RTT accepts at most 16 search ranges"));
    }
    for range in selected_ranges {
        let start = unsigned_argument(
            optional_field(range, "address")?
                .ok_or_else(|| BridgeError::new("RTT range requires address and length"))?,
            u32::MAX,
        )?;
        let length = unsigned_argument(
            optional_field(range, "length")?
                .ok_or_else(|| BridgeError::new("RTT range requires address and length"))?,
            0x200000,
        )?;
        if length == 0 || u64::from(start) + u64::from(length) > 0x1_0000_0000 {
            return Err(BridgeError::new("RTT search range exceeds address space"));
        }
        parameters.ranges.push((start, length));
    }
    if parameters.has_address
        && u64::from(parameters.control_block_address)
            + 24
            + u64::from(parameters.channel as u32 + 1) * 24
            > 0x1_0000_0000
    {
        return Err(BridgeError::new("RTT descriptor exceeds address space"));
    }
    Ok(parameters)
}

/// RTT 环形缓冲区的可读窗口与分段读取计划。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingReadPlan {
    /// 当前可读字节数。
    pub available: u32,
    /// 本次计划读取字节数。
    pub read_length: u32,
    /// 从读偏移到缓冲区尾部的第一段长度。
    pub first_length: u32,
    /// 回绕后从缓冲区头部读取的第二段长度。
    pub second_length: u32,
    /// 消费成功后应写入的新读偏移。
    pub new_read_offset: u32,
}

impl RingReadPlan {
    /// 转换为与 C++/Python 版本兼容的 JSON 字段形状。
    pub fn to_json(&self) -> Value {
        json!({
            "available": self.available,
            "readLength": self.read_length,
            "firstLength": self.first_length,
            "secondLength": self.second_length,
            "newReadOffset": self.new_read_offset,
        })
    }
}

/// 计算 RTT 环形缓冲区的可读部分，明确区分尾段与回绕段。
///
/// # Errors
/// 缓冲区大小为 0 或任一偏移越界时返回 `BridgeError`，避免损坏描述符触发内存读写。
pub fn ring_read_plan(
    buffer_size: u32,
    write_offset: u32,
    read_offset: u32,
    maximum_bytes: i32,
) -> Result<RingReadPlan> {
    if buffer_size == 0 || write_offset >= buffer_size || read_offset >= buffer_size {
        return Err(BridgeError::new("Invalid RTT ring descriptor"));
    }
    let available = if write_offset >= read_offset {
        write_offset - read_offset
    } else {
        buffer_size - read_offset + write_offset
    };
    let read_length = std::cmp::min(available, maximum_bytes as u32);
    let first_length = std::cmp::min(read_length, buffer_size - read_offset);
    let new_read_offset =
        ((u64::from(read_offset) + u64::from(read_length)) % u64::from(buffer_size)) as u32;
    Ok(RingReadPlan {
        available,
        read_length,
        first_length,
        second_length: read_length - first_length,
        new_read_offset,
    })
}

/// 按小端字节序解码 4 字节 RTT 读偏移。
fn decode_le_u32(bytes: &[u8]) -> Result<u32> {
    let array: [u8; 4] = bytes
        .try_into()
        .map_err(|_| BridgeError::new("Expected 4-byte RTT offset"))?;
    Ok(u32::from_le_bytes(array))
}

// ---- SEGGER RTT 参数、环缓冲计划与读/消费流程 ----

/// 扫描 RTT 控制块、读取所选 up-buffer，并在明确请求时消费数据。
///
/// `consume=true` 会先校验并完整读取所有分段，再重新核对当前 RdOff，
/// 成功后才提交目标 RAM 中的新读偏移；未发现 RTT 时返回 `found=0, ok=false`。
pub fn read_rtt<F, M>(
    arguments: &Value,
    config: &Value,
    run_lua: &F,
    read_memory: &M,
) -> Result<Value>
where
    F: Fn(&LuaRequest) -> Result<String> + ?Sized,
    M: Fn(u32, i32) -> Result<Vec<u8>> + ?Sized,
{
    let parameters = rtt_parameters(arguments, config)?;
    let timeout_ms = bounded_integer(
        optional_section(config, "adapter")?,
        "timeout_ms",
        8000,
        100,
        60000,
    )?;
    let mut control_block = parameters.control_block_address;
    let mut memory_reads: Vec<Value> = Vec::new();

    // 统一渲染、校验并执行 Lua 请求，避免重复脚本构造逻辑。
    let execute = |source: &str,
                   values: &BTreeMap<String, String>,
                   begin: &str,
                   end: &str,
                   label: &str|
     -> Result<String> {
        let request = LuaRequest {
            script: render_template(source, values)?,
            begin_marker: begin.to_owned(),
            end_marker: end.to_owned(),
            script_label: label.to_owned(),
            timeout_ms,
        };
        validate_lua_request(&request)?;
        run_lua(&request)
    };
    let output = |raw: &str, data: Value, descriptor: Value, reads: &[Value]| -> Value {
        json!({
            "transport": "h7tool_hid/function_64_lua + function_61_print_poll",
            "script": "generated/rtt_read.lua",
            "descriptor": descriptor,
            "memory_reads": reads,
            "result": {
                "raw": raw,
                "format": "h7tool_rtt_read",
                "data": data
            }
        })
    };

    // 未指定控制块地址时，先按配置范围搜索 "SEGGER RTT" 签名。
    if !parameters.has_address {
        let mut range_list = String::new();
        for (start, length) in &parameters.ranges {
            if !range_list.is_empty() {
                range_list.push(',');
            }
            range_list.push_str(&format!(
                "{{{},{}}}",
                format_hex(u64::from(*start)),
                format_hex(u64::from(*length))
            ));
        }
        let mut values = BTreeMap::new();
        values.insert("lua_ranges".to_owned(), range_list);
        let raw = execute(
            lua_templates::RTT_SCAN,
            &values,
            "H7TOOL_RTT_SCAN_BEGIN",
            "H7TOOL_RTT_SCAN_END",
            "generated/rtt_scan.lua",
        )?;
        let scan_data = parse_diagnostic_fields(&raw)?;
        if has_key(&scan_data, "errors") {
            return Err(BridgeError::new(format!(
                "RTT scan reported Lua error: {raw}"
            )));
        }
        if scan_data.get("found").and_then(Value::as_i64) != Some(1) {
            return Ok(output(
                &raw,
                json!({
                    "found": 0, "ok": false, "read_len": 0, "rtt_hex": "",
                    "rtt_bytes": [], "rtt_text": ""
                }),
                Value::Null,
                &memory_reads,
            ));
        }
        let address_value = scan_data
            .get("control_block")
            .ok_or_else(|| BridgeError::new("RTT scan missing control block address"))?;
        control_block = unsigned_argument(address_value, u32::MAX)?;
    }

    // 24 字节控制块头 + channel * 24 字节 up 描述符；读偏移位于描述符 +16。
    let descriptor_address =
        u64::from(control_block) + 24 + u64::from(parameters.channel as u32) * 24;
    if descriptor_address + 24 > 0x1_0000_0000 {
        return Err(BridgeError::new("RTT descriptor address overflow"));
    }
    let mut descriptor_values = BTreeMap::new();
    descriptor_values.insert(
        "control_block_address".to_owned(),
        format!("{control_block:X}"),
    );
    descriptor_values.insert("channel".to_owned(), parameters.channel.to_string());
    let raw = execute(
        lua_templates::RTT_DESCRIPTOR,
        &descriptor_values,
        "RB",
        "RE",
        "generated/rtt_descriptor.lua",
    )?;
    let mut data = parse_diagnostic_fields(&raw)?;
    let descriptor = json!({ "raw": raw, "data": data });
    if has_key(&data, "errors") {
        return Err(BridgeError::new(format!(
            "RTT descriptor reported Lua error: {raw}"
        )));
    }
    if let Some(map) = data.as_object_mut() {
        map.insert(
            "control_block".to_owned(),
            json!(format_hex(u64::from(control_block))),
        );
        map.insert("consume".to_owned(), json!(i32::from(parameters.consume)));
        map.insert("consume_written".to_owned(), json!(0));
    }
    if data.get("found").and_then(Value::as_i64) != Some(1) {
        if let Some(map) = data.as_object_mut() {
            map.insert("rtt_bytes".to_owned(), json!([]));
            map.insert("rtt_hex".to_owned(), json!(""));
            map.insert("rtt_text".to_owned(), json!(""));
            map.insert("ok".to_owned(), json!(false));
        }
        return Ok(output(&raw, data, descriptor, &memory_reads));
    }

    let required_value = |data: &Value, key: &str| -> Result<u32> {
        let value = data
            .get(key)
            .ok_or_else(|| BridgeError::new(format!("RTT descriptor missing {key}")))?;
        unsigned_argument(value, u32::MAX)
    };
    let up_buffers = required_value(&data, "max_up_buffers")?;
    if up_buffers == 0 || parameters.channel >= up_buffers as i32 {
        return Err(BridgeError::new("RTT channel outside available up buffers"));
    }
    let buffer_address = required_value(&data, "buffer_address")?;
    let buffer_size = required_value(&data, "buffer_size")?;
    let write_offset = required_value(&data, "write_offset")?;
    let read_offset = required_value(&data, "read_offset")?;
    if buffer_address == 0 || u64::from(buffer_address) + u64::from(buffer_size) > 0x1_0000_0000 {
        return Err(BridgeError::new("RTT buffer address invalid"));
    }
    let plan = ring_read_plan(
        buffer_size,
        write_offset,
        read_offset,
        parameters.maximum_bytes,
    )?;
    let mut bytes: Vec<u8> = Vec::new();

    // 按 512 字节分块读取尾段与回绕段，单块失败时不修改目标读偏移。
    let mut append_part = |start_address: u32, length: u32| -> Result<()> {
        let mut offset = 0u32;
        while offset < length {
            let chunk_length = std::cmp::min(512u32, length - offset) as i32;
            let address = start_address + offset;
            let chunk = read_memory(address, chunk_length)?;
            if chunk.len() != chunk_length as usize {
                return Err(BridgeError::new(
                    "RTT memory read incomplete; read offset was not changed",
                ));
            }
            memory_reads.push(json!({
                "address": format_hex(u64::from(address)),
                "length": chunk_length,
                "data_hex": bytes_to_hex(&chunk),
            }));
            bytes.extend_from_slice(&chunk);
            offset += chunk_length as u32;
        }
        Ok(())
    };
    append_part(buffer_address + read_offset, plan.first_length)?;
    append_part(buffer_address, plan.second_length)?;

    if let Some(map) = data.as_object_mut() {
        map.insert("available".to_owned(), json!(plan.available));
        map.insert("read_len".to_owned(), json!(bytes.len()));
        map.insert("new_read_offset".to_owned(), json!(plan.new_read_offset));
        map.insert("rtt_hex".to_owned(), json!(bytes_to_hex(&bytes)));
        map.insert("rtt_text".to_owned(), json!(decoded_utf8_text(&bytes)));
        let byte_strings: Vec<Value> = bytes
            .iter()
            .map(|byte| json!(format!("{byte:02X}")))
            .collect();
        map.insert("rtt_bytes".to_owned(), json!(byte_strings));
    }

    // 消费前重新读取 RdOff，防止覆盖另一个 RTT 客户端的并发进度。
    if parameters.consume && !bytes.is_empty() {
        let offset_address = descriptor_address + 16;
        let current_offset = read_memory(offset_address as u32, 4)?;
        let actual_offset = decode_le_u32(&current_offset)?;
        if actual_offset != read_offset {
            return Err(BridgeError::new(
                "RTT read offset changed concurrently; consume aborted",
            ));
        }
        let mut consume_values = BTreeMap::new();
        consume_values.insert("consume_address".to_owned(), format!("{offset_address:X}"));
        consume_values.insert(
            "new_read_offset".to_owned(),
            plan.new_read_offset.to_string(),
        );
        let consume_raw = execute(
            lua_templates::RTT_CONSUME,
            &consume_values,
            "H7TOOL_RTT_CONSUME_BEGIN",
            "H7TOOL_RTT_CONSUME_END",
            "generated/rtt_consume.lua",
        )?;
        let consume_data = parse_diagnostic_fields(&consume_raw)?;
        if has_key(&consume_data, "errors")
            || consume_data.get("consume_written").and_then(Value::as_i64) != Some(1)
        {
            return Err(BridgeError::new("RTT consume did not execute"));
        }
        let committed = read_memory(offset_address as u32, 4)?;
        if decode_le_u32(&committed)? != plan.new_read_offset {
            return Err(BridgeError::new("RTT consume write could not be verified"));
        }
        if let Some(map) = data.as_object_mut() {
            map.insert("consume_written".to_owned(), json!(1));
        }
    }

    if let Some(map) = data.as_object_mut() {
        map.insert("ok".to_owned(), json!(true));
    }
    Ok(output(&raw, data, descriptor, &memory_reads))
}
