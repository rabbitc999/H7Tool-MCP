//! H7-TOOL 协议帧与诊断文本处理。
//!
//! 本模块实现 Modbus RTU CRC-16/IBM、大小端整数字节追加、function 0x61
//! 跨 HID 报告重组、Lua 诊断标记匹配，以及 `pg_read_mem` 内存转储的解析与
//! 脚本生成。所有函数都不使用可能 panic 的索引或整数溢出运算。

use crate::error::{BridgeError, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// HID 单报告最大有效载荷（不含 report ID 字节）。
pub const HID_PAYLOAD_SIZE: usize = 1024;
/// function 0x61 响应允许的最大声明帧长（4096 字节载荷 + 10 字节头尾）。
pub const MAX_PRINT_FRAME_SIZE: usize = 4106;
/// function 0x66 请求/响应允许的最大负载（固件构造函数 0x42bfe8 的上限 0x3ff0）。
pub const MAX_CHANNEL_PAYLOAD: usize = 0x3FF0;
/// function 0x66 响应头长度由 unit(1) + 0x66(1) + channel(2) + field(4) + len(4) + status(1) 组成。
pub const CHANNEL_RESPONSE_HEADER: usize = 13;
/// function 0x66 单帧最大长度（12 字节头 + 1 字节 status + 负载 + 2 字节 CRC）。
pub const MAX_CHANNEL_FRAME_SIZE: usize = MAX_CHANNEL_PAYLOAD + CHANNEL_RESPONSE_HEADER + 2;
/// function 0x66 请求帧固定开销由 unit(1) + opcode(1) + channel(2) + fieldA(4) + len(4) + CRC(2) 组成。
pub const CHANNEL_REQUEST_OVERHEAD: usize = 14;
/// 单条 1024 字节 HID 报告内可携带的 function 0x66 请求 body 上限。
pub const MAX_CHANNEL_REQUEST_BODY: usize = HID_PAYLOAD_SIZE - CHANNEL_REQUEST_OVERHEAD;
/// 通道 0x300（DAP 控制台）请求 body 上限（固件 0x44400c 的检查窗口）。
pub const MAX_DAP_BODY: usize = 0x200;
/// 通道 0x300（DAP 控制台）响应 payload 上限（固件 0x4460b8 截断到 0x600）。
pub const MAX_DAP_RESPONSE: usize = 0x600;
/// 接收流缓冲区上限，防止异常固件输出耗尽内存。
pub const MAX_STREAM_BUFFER: usize = 64 * 1024;
/// Lua 诊断输出上限，防止异常固件响应耗尽内存。
pub const MAX_DIAGNOSTIC_OUTPUT: usize = 1024 * 1024;

// ---- 十六进制与诊断文本辅助 ----

/// 将无符号数格式化为带 `0x` 前缀的大写十六进制字符串（默认至少 8 位）。
pub fn format_hex(value: u64) -> String {
    format_hex_padded(value, 8)
}

/// 按指定最小位数格式化带 `0x` 前缀的大写十六进制字符串。
///
/// # Arguments
/// `value` - 待格式化的数值。
/// `width` - 最少十六进制位数；高位不会被截断。
pub fn format_hex_padded(value: u64, width: usize) -> String {
    format!("0x{value:0width$X}")
}

/// 去掉字符串两端的空白与 NUL，保留中间的二进制内容。
pub fn trim_text(text: &str) -> &str {
    text.trim_matches(|ch| matches!(ch, ' ' | '\r' | '\n' | '\t' | '\0'))
}

/// 判断诊断标记是否作为完整输出行出现。
///
/// 短标记 `RB` / `RE` 也按完整行匹配，避免误命中其他文本中的子串。
pub fn contains_diagnostic_marker(text: &str, marker: &str) -> bool {
    text.lines().any(|line| trim_text(line) == marker)
}

// ---- Modbus RTU CRC 与大端整数字节操作 ----

/// 计算 Modbus RTU CRC-16/IBM（初值 `0xFFFF`，多项式 `0xA001`）。
///
/// # Arguments
/// `bytes` - 输入帧缓冲区。
/// `length` - 参与校验的前缀长度；超出缓冲区长度时只计算可用部分。
pub fn modbus_crc16(bytes: &[u8], length: usize) -> u16 {
    let mut checksum: u16 = 0xFFFF;
    for &byte in bytes.iter().take(length) {
        checksum ^= u16::from(byte);
        for _ in 0..8 {
            checksum = if checksum & 1 != 0 {
                (checksum >> 1) ^ 0xA001
            } else {
                checksum >> 1
            };
        }
    }
    checksum
}

/// 在帧尾追加低字节在前的 Modbus CRC（不含 HID report ID）。
pub fn append_modbus_crc(frame: &mut Vec<u8>) {
    let checksum = modbus_crc16(frame, frame.len());
    frame.push((checksum & 0xFF) as u8);
    frame.push((checksum >> 8) as u8);
}

/// 验证带填充 HID 载荷中的 RTU 帧前缀及 CRC。
///
/// 返回 `false` 而不抛错，供轮询循环静默跳过非目标报告。
pub fn is_valid_modbus_frame(frame: &[u8], length: usize) -> bool {
    if length < 4 || length > frame.len() {
        return false;
    }
    let low = match frame.get(length - 2) {
        Some(byte) => *byte,
        None => return false,
    };
    let high = match frame.get(length - 1) {
        Some(byte) => *byte,
        None => return false,
    };
    modbus_crc16(frame, length - 2) == (u16::from(low) | (u16::from(high) << 8))
}

/// 以网络字节序追加两个字节。
pub fn append_be16(bytes: &mut Vec<u8>, value: u32) {
    bytes.push(((value >> 8) & 0xFF) as u8);
    bytes.push((value & 0xFF) as u8);
}

/// 以网络字节序追加四个字节。
pub fn append_be32(bytes: &mut Vec<u8>, value: u32) {
    bytes.push(((value >> 24) & 0xFF) as u8);
    bytes.push(((value >> 16) & 0xFF) as u8);
    bytes.push(((value >> 8) & 0xFF) as u8);
    bytes.push((value & 0xFF) as u8);
}

/// 从缓冲区指定位置读取 16 位大端整数，越界时返回 `BridgeError`。
pub fn read_be16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| BridgeError::new("Truncated big-endian 16-bit field"))?;
    let array: [u8; 2] = slice
        .try_into()
        .map_err(|_| BridgeError::new("Invalid big-endian 16-bit field"))?;
    Ok(u16::from_be_bytes(array))
}

/// 从缓冲区指定位置读取 32 位大端整数，越界时返回 `BridgeError`。
pub fn read_be32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| BridgeError::new("Truncated big-endian 32-bit field"))?;
    let array: [u8; 4] = slice
        .try_into()
        .map_err(|_| BridgeError::new("Invalid big-endian 32-bit field"))?;
    Ok(u32::from_be_bytes(array))
}

// ---- function 0x61 打印帧重组 ----

/// 重组 function 0x61 的跨 HID 报告响应，CRC 只覆盖声明帧长内的实际帧。
///
/// 固件响应头为 `report_id(1) | 0x61(1) | channel(2) | length(4)`，
/// 缓冲区尾部可能带 `FF` 填充，必须按声明长度裁剪后再校验整帧 CRC。
#[derive(Debug, Default)]
pub struct PrintFrameAssembler {
    pending: Vec<u8>,
    expected: usize,
}

impl PrintFrameAssembler {
    /// 创建空重组器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一份 1024 字节报告载荷；完整帧尚未到达时返回空数组。
    ///
    /// # Errors
    /// 声明帧超过 4096 字节有效载荷，或整帧 CRC 不匹配时返回 `BridgeError`。
    pub fn append(&mut self, report: &[u8]) -> Result<Vec<u8>> {
        // 仅在首片报告中解析 32 位大端声明长度，并拒绝 32 位超长长度。
        if self.pending.is_empty() {
            if report.len() < 8 || report.first() != Some(&1) || report.get(1) != Some(&0x61) {
                return Ok(Vec::new());
            }
            let declared = read_be32(report, 4)? as usize;
            self.expected = declared
                .checked_add(10)
                .ok_or_else(|| BridgeError::new("Print response length overflow"))?;
            if self.expected > MAX_PRINT_FRAME_SIZE {
                return Err(BridgeError::new("Print response exceeds 4096-byte payload"));
            }
        }

        // 按尚未接收的字节数截取报告，忽略声明帧之外的 HID 填充。
        let remaining = self
            .expected
            .checked_sub(self.pending.len())
            .ok_or_else(|| BridgeError::new("Print frame assembler state corrupted"))?;
        let count = std::cmp::min(report.len(), remaining);
        if let Some(part) = report.get(..count) {
            self.pending.extend_from_slice(part);
        }
        if self.pending.len() < self.expected {
            return Ok(Vec::new());
        }

        let frame = std::mem::take(&mut self.pending);
        self.expected = 0;
        if !is_valid_modbus_frame(&frame, frame.len()) {
            return Err(BridgeError::new("Invalid print response CRC"));
        }
        Ok(frame)
    }

    /// 是否存在尚未完成的跨报告帧。
    pub fn pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

// ---- pg_read_mem 诊断输出解析与固件噪声过滤 ----

/// 整理带偏移的目标内存输出并检查完整性。
///
/// # Arguments
/// `raw` - Lua 原始诊断文本。
/// `address` - 请求的目标起始地址。
/// `length` - 请求的字节数。
///
/// # Errors
/// 十六进制字节非法、分段缺失或分段重叠时返回 `BridgeError`。
pub fn parse_memory_output(raw: &str, address: u32, length: i32) -> Result<Value> {
    let mut chunks: BTreeMap<i32, Vec<String>> = BTreeMap::new();
    let mut read_value: Option<Value> = None;

    for line in raw.lines() {
        let line = trim_text(line);
        // `read=` 可能是整数，也可能是固件给出的说明文本。
        if let Some(rest) = line.strip_prefix("read=") {
            read_value = Some(match rest.parse::<i64>() {
                Ok(number) => json!(number),
                Err(_) => json!(rest),
            });
        }
        // 解析形如 `data[16]=11 12` 的 16 字节分段输出。
        if let Some(rest) = line.strip_prefix("data[") {
            if let Some((offset_text, payload)) = rest.split_once("]=") {
                if !offset_text.is_empty() && offset_text.bytes().all(|b| b.is_ascii_digit()) {
                    let offset: i32 = offset_text
                        .parse()
                        .map_err(|_| BridgeError::new("Invalid memory chunk offset"))?;
                    for token in payload.split_whitespace() {
                        if token.len() != 2 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(BridgeError::new("Invalid memory hex output"));
                        }
                        chunks.entry(offset).or_default().push(token.to_uppercase());
                    }
                }
            }
        }
    }

    let mut bytes: Vec<String> = Vec::new();
    let mut next_offset: i32 = 0;
    for (offset, values) in chunks {
        if offset != next_offset {
            return Err(BridgeError::new("Missing/overlapping memory chunk"));
        }
        for value in values {
            bytes.push(value);
            next_offset += 1;
        }
    }

    let joined = bytes.join(" ");
    let ok = read_value.as_ref() == Some(&json!(1)) && next_offset == length;
    let mut data = json!({
        "address": format_hex(u64::from(address)),
        "length": length,
        "data_bytes": bytes,
        "data_hex": joined,
        "ok": ok,
    });
    // 仅在固件输出包含 read= 行时写入 read 字段，保持与 C++ 版形状一致。
    if let (Some(map), Some(read)) = (data.as_object_mut(), read_value) {
        map.insert("read".to_owned(), read);
    }
    Ok(json!({ "raw": raw, "format": "h7tool_read_memory", "data": data }))
}

/// 固件启动期日志噪声行前缀（2.34 设备 ESP32 WiFi 重试输出）。
const FIRMWARE_NOISE_PREFIX: &str = "[WiFi]";

/// 去掉固件自行打印的 `[WiFi]` 噪声行，保留其余文本并统一为 `\n` 换行。
pub fn strip_firmware_noise(raw: &str) -> String {
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| !line.trim_start().starts_with(FIRMWARE_NOISE_PREFIX))
        .collect();
    kept.join("\n")
}

// ---- function 0x66 数据通道分类 ----

/// function 0x66 数据通道的类别（由 PC 2.3.4 静态分析 0x42bfe8 / 0x4460b8 得出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelClass {
    /// 请求携带内联 body，响应为 15 字节纯状态 ACK（通道 2、3、0x212、0x213）。
    Upload,
    /// 响应携带 payload，请求为 14 字节无 body 头（通道 0、1、0x100..0x211 等）。
    Download,
    /// 无 body 的 4 字节控制命令，响应为 15 字节纯状态 ACK（通道 0x200、0x202）。
    Control,
    /// DAP 控制台同步交换，请求带内联 body（≤0x200），响应 payload 最长 0x600（通道 0x300）。
    DapExchange,
    /// 未在 PC 2.3.4 中出现的通道。
    Unknown,
}

impl ChannelClass {
    /// 用于 JSON 输出的稳定小写标识。
    pub fn name(self) -> &'static str {
        match self {
            ChannelClass::Upload => "upload",
            ChannelClass::Download => "download",
            ChannelClass::Control => "control",
            ChannelClass::DapExchange => "dap_exchange",
            ChannelClass::Unknown => "unknown",
        }
    }

    /// 请求帧是否携带内联 body（0x42bfe8 的拷贝条件链）。
    pub fn accepts_request_body(self) -> bool {
        matches!(self, ChannelClass::Upload | ChannelClass::DapExchange)
    }
}

/// 查询通道类别；集合与 PC 2.3.4 的构造/解析分支一致。
pub fn channel_class(channel: u16) -> ChannelClass {
    match channel {
        2 | 3 | 0x212 | 0x213 => ChannelClass::Upload,
        0x300 => ChannelClass::DapExchange,
        0x200 | 0x202 => ChannelClass::Control,
        0 | 1 | 0x100 | 0x101 | 0x102 | 0x201 | 0x203 | 0x204 | 0x210 | 0x211 => {
            ChannelClass::Download
        }
        _ => ChannelClass::Unknown,
    }
}

/// 响应是否按 `len` 字段跟随 payload；`None` 表示响应分帧未文档化（0x212/0x213）。
///
/// ACK-only 通道 `{2, 3, 0x200, 0x202}` 的响应恒为 15 字节；
/// 其余已知通道响应总长为 `13 + len + 2`（`0x4453ec` 的 `len + 0xf` 规则）。
pub fn channel_response_has_payload(channel: u16) -> Option<bool> {
    match channel {
        2 | 3 | 0x200 | 0x202 => Some(false),
        0 | 1 | 0x100 | 0x101 | 0x102 | 0x201 | 0x203 | 0x204 | 0x210 | 0x211 | 0x300 => Some(true),
        _ => None,
    }
}

/// 通道响应 payload 上限。
pub fn channel_payload_limit(channel: u16) -> usize {
    if channel == 0x300 {
        MAX_DAP_RESPONSE
    } else {
        MAX_CHANNEL_PAYLOAD
    }
}

// ---- function 0x66 请求构造与响应解析 ----

/// 构造 function 0x66 数据通道请求帧（对应固件 PC 端构造函数 0x42bfe8）。
///
/// 帧格式为 `01 66 ch(u16 BE) fieldA(u32 BE) len(u32 BE) [body] CRC16(LE)`。
/// 只有 Upload / DapExchange 类通道会写入内联 body；其余通道 `len` 仅声明
/// 期望读取的长度且 `body` 必须为空。CRC 覆盖从 unit 到 body 末尾的全部字节。
///
/// # Errors
/// 通道未知、`length` 超过 `0x3FF0`、body 长度与 `length` 不一致，或对不
/// 接受 body 的通道提供 body 时返回 `BridgeError`。
pub fn build_channel_request(
    channel: u16,
    field_a: u32,
    length: u32,
    body: &[u8],
) -> Result<Vec<u8>> {
    let class = channel_class(channel);
    if class == ChannelClass::Unknown {
        return Err(BridgeError::new(format!(
            "Unsupported function 0x66 channel: 0x{channel:04X}"
        )));
    }
    if length as usize > MAX_CHANNEL_PAYLOAD {
        return Err(BridgeError::new(format!(
            "Channel payload exceeds {MAX_CHANNEL_PAYLOAD} bytes"
        )));
    }
    if class.accepts_request_body() {
        if body.len() != length as usize {
            return Err(BridgeError::new(
                "Channel request length must equal the inline body size",
            ));
        }
    } else if !body.is_empty() {
        return Err(BridgeError::new(
            "This function 0x66 channel does not accept an inline body",
        ));
    }
    let mut frame = Vec::with_capacity(CHANNEL_REQUEST_OVERHEAD + body.len());
    frame.push(1);
    frame.push(0x66);
    append_be16(&mut frame, u32::from(channel));
    append_be32(&mut frame, field_a);
    append_be32(&mut frame, length);
    if class.accepts_request_body() {
        frame.extend_from_slice(body);
    }
    append_modbus_crc(&mut frame);
    Ok(frame)
}

/// 解析后的 function 0x66 通道响应（对应 PC 端处理器 0x4460b8）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelResponse {
    /// 通道号（大端 16 位，位于字节 2..4）。
    pub channel: u16,
    /// 主机缓冲区地址 cookie（固件原样回显，不 dereference）。
    pub field_a: u32,
    /// 帧头声明的长度字段（ACK-only 通道无实际 payload）。
    pub declared_length: u32,
    /// 状态字节中 0 表示成功，0xFF 为 0x300 交换前的“未应答”初值，其它非 0 视为失败。
    pub status: u8,
    /// 实际 payload（ACK-only 通道恒为空）。
    pub payload: Vec<u8>,
}

/// 校验并解析一帧完整的 function 0x66 响应。
///
/// # Errors
/// 不是 0x66 帧、CRC 错误、通道未知/分帧未文档化、声明长度超过通道上限，
/// 或实际长度与声明不符时返回 `BridgeError`。
pub fn parse_channel_response(frame: &[u8]) -> Result<ChannelResponse> {
    if frame.len() < CHANNEL_RESPONSE_HEADER + 2
        || frame.first() != Some(&1)
        || frame.get(1) != Some(&0x66)
    {
        return Err(BridgeError::new("Not a function 0x66 response frame"));
    }
    let has_payload = channel_response_has_payload(read_be16(frame, 2)?).ok_or_else(|| {
        BridgeError::new("Function 0x66 response channel has no documented framing")
    })?;
    if !is_valid_modbus_frame(frame, frame.len()) {
        return Err(BridgeError::new("Invalid function 0x66 response CRC"));
    }
    let channel = read_be16(frame, 2)?;
    let field_a = read_be32(frame, 4)?;
    let declared = read_be32(frame, 8)?;
    let status = *frame
        .get(12)
        .ok_or_else(|| BridgeError::new("Truncated function 0x66 response"))?;
    if !has_payload {
        if frame.len() != CHANNEL_RESPONSE_HEADER + 2 {
            return Err(BridgeError::new(
                "Function 0x66 ACK frame has unexpected length",
            ));
        }
        return Ok(ChannelResponse {
            channel,
            field_a,
            declared_length: declared,
            status,
            payload: Vec::new(),
        });
    }
    let limit = channel_payload_limit(channel);
    let payload_len = usize::try_from(declared)
        .ok()
        .filter(|length| *length <= limit)
        .ok_or_else(|| {
            BridgeError::new(format!(
                "Function 0x66 payload exceeds channel limit ({limit} bytes)"
            ))
        })?;
    let expected = CHANNEL_RESPONSE_HEADER + payload_len + 2;
    if frame.len() != expected {
        return Err(BridgeError::new(
            "Function 0x66 response length does not match declared length",
        ));
    }
    let payload = frame
        .get(CHANNEL_RESPONSE_HEADER..CHANNEL_RESPONSE_HEADER + payload_len)
        .ok_or_else(|| BridgeError::new("Truncated function 0x66 payload"))?
        .to_vec();
    Ok(ChannelResponse {
        channel,
        field_a,
        declared_length: declared,
        status,
        payload,
    })
}

// ---- 接收流分帧与跨报告重组 ----

/// 数据流中一帧的预期长度判定结果（对应 PC 端 `0x444eb4` / `0x4453ec`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameLength {
    /// 已能确定完整帧长度（字节数）。
    Complete(usize),
    /// 帧头尚不完整，需要继续累积报告。
    NeedMore,
    /// 非法帧头、长度越界或该 opcode 的分帧未实现。
    Invalid,
}

/// 根据流首字节计算一帧标准响应的完整长度。
///
/// 仅覆盖 MCP 使用的无状态帧，包括 function 0x61 打印、0x64 Lua 上传、0x65、
/// 0x66 数据通道、0x60、0x01/0x02 与 Modbus 异常响应（bit7=1 固定 5 字节）。
/// function 0x03/0x04/0x0F/0x10 的长度依赖上一次请求计数，不在此处解码。
pub fn stream_frame_length(data: &[u8]) -> FrameLength {
    let Some(opcode) = data.get(1).copied() else {
        return FrameLength::NeedMore;
    };
    if opcode & 0x80 != 0 {
        return FrameLength::Complete(5);
    }
    match opcode {
        0x01 | 0x02 => match data.get(2) {
            Some(count) => FrameLength::Complete(usize::from(*count) + 5),
            None => FrameLength::NeedMore,
        },
        0x60 => FrameLength::Complete(0x13),
        0x61 => {
            if data.len() < 8 {
                return FrameLength::NeedMore;
            }
            match read_be32(data, 4) {
                Ok(length) => usize::try_from(length)
                    .ok()
                    .and_then(|value| value.checked_add(10))
                    .filter(|total| *total <= MAX_PRINT_FRAME_SIZE)
                    .map(FrameLength::Complete)
                    .unwrap_or(FrameLength::Invalid),
                Err(_) => FrameLength::Invalid,
            }
        }
        0x64 => FrameLength::Complete(19),
        0x65 => match data.get(2) {
            Some(length) => FrameLength::Complete(usize::from(*length) + 6),
            None => FrameLength::NeedMore,
        },
        0x66 => {
            if data.len() < CHANNEL_RESPONSE_HEADER {
                return FrameLength::NeedMore;
            }
            let channel = match read_be16(data, 2) {
                Ok(value) => value,
                Err(_) => return FrameLength::Invalid,
            };
            match channel_response_has_payload(channel) {
                None => FrameLength::Invalid,
                Some(false) => FrameLength::Complete(CHANNEL_RESPONSE_HEADER + 2),
                Some(true) => {
                    let declared = match read_be32(data, 8) {
                        Ok(value) => value,
                        Err(_) => return FrameLength::Invalid,
                    };
                    let limit = channel_payload_limit(channel);
                    usize::try_from(declared)
                        .ok()
                        .filter(|length| *length <= limit)
                        .and_then(|length| length.checked_add(CHANNEL_RESPONSE_HEADER + 2))
                        .map(FrameLength::Complete)
                        .unwrap_or(FrameLength::Invalid)
                }
            }
        }
        _ => FrameLength::Invalid,
    }
}

/// 将不断到达的 HID 报告重组为完整标准帧。
///
/// 兼容两种流首标记，分别是 `0x01`（普通帧）与 `0xc8`（6 字节长帧前缀 + 内层 `0x01` 帧，
/// 对应 PC 2.3.4 接收函数 0x4468a4 / 0x4459f8）。报告尾部的零/非帧填充会在
/// 完整帧取出后被丢弃；非法首字节会清空缓冲重新同步。
#[derive(Debug, Default)]
pub struct ChannelStreamDecoder {
    buffer: Vec<u8>,
}

impl ChannelStreamDecoder {
    /// 创建空重组器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否还有未凑齐的帧数据。
    pub fn pending(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// 清空内部缓冲。
    pub fn reset(&mut self) {
        self.buffer.clear();
    }

    /// 追加一份报告载荷，返回本次凑齐的所有内层标准帧（按到达顺序）。
    pub fn push(&mut self, report: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        if report.is_empty() {
            return frames;
        }
        if self.buffer.len().saturating_add(report.len()) > MAX_STREAM_BUFFER {
            self.buffer.clear();
            return frames;
        }
        self.buffer.extend_from_slice(report);
        while let Some(first) = self.buffer.first().copied() {
            let header = if first == 1 {
                0usize
            } else if first == 0xc8 {
                if self.buffer.len() < 6 {
                    break;
                }
                6usize
            } else {
                // 0x00 为报告填充，其它字节为杂散数据，丢弃当前缓冲并等待下一报告。
                self.buffer.clear();
                break;
            };
            let length = match self.buffer.get(header..).map(stream_frame_length) {
                None | Some(FrameLength::Invalid) => {
                    self.buffer.clear();
                    break;
                }
                Some(FrameLength::NeedMore) => break,
                Some(FrameLength::Complete(length)) => length,
            };
            let total = match header.checked_add(length) {
                Some(total) if total <= self.buffer.len() => total,
                _ => break,
            };
            match self.buffer.get(header..header + length) {
                Some(inner) => frames.push(inner.to_vec()),
                None => {
                    self.buffer.clear();
                    break;
                }
            }
            self.buffer.drain(..total);
        }
        frames
    }
}

// ---- 只读目标内存 Lua 脚本生成 ----

/// 构造 `pg_init` / `pg_read_mem` 的只读目标内存脚本。
///
/// 生成含成对 `H7TOOL_MEM` 标记及 16 字节打印分段的 Lua；`pg_init` 可能
/// 没有返回值，必须先保存在局部变量再转换为字符串。
pub fn memory_read_script(address: u32, length: i32) -> String {
    format!(
        "print(\"H7TOOL_MEM_BEGIN\")\nlocal A={}\nlocal L={}\n\
if pg_init then local r=pg_init() print(\"pg_init=\"..tostring(r)) end\n\
print(string.format(\"address=0x%08X\",A))\n\
print(\"length=\"..L)\n\
if pg_read_mem then\n\
 local ok,b=pg_read_mem(A,L)\n\
 print(\"read=\"..ok)\n\
 if ok==1 and b then\n\
  for o=1,#b,16 do\n\
   local r=\"\"\n\
   for i=o,math.min(o+15,#b) do r=r..string.format(\"%02X \",string.byte(b,i)) end\n\
   print(string.format(\"data[%d]=\",o-1)..r)\n\
  end\n\
 end\n\
else print(\"read=unavailable\") end\n\
print(\"H7TOOL_MEM_END\")\n",
        format_hex(u64::from(address)),
        length
    )
}
