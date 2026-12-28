//! 固件 V2.34 新增只读 Lua API 与 function 0x66 数据通道的纯逻辑封装。
//!
//! - `device_info` 调用 `get_hard_info` / `get_tvcc` / `read_analog` / `read_adc` /
//!   `get_lua_stack_top` 等只读 API，并解析为结构化 JSON。
//! - `swd_status` 调用 `swd_CheckDAP` 与只读的 `pg_swd("RDP"/"RAP", 0)`，
//!   不执行任何写 DP/AP 寄存器或复位目标的命令。
//! - `channel_transact` 构造与解析 function 0x66 数据通道帧（协议细节仅来自
//!   PC 2.3.4 静态逆向，通道语义尚未在真机上验证）。
//!
//! 本模块不直接访问硬件，全部函数可在无设备时通过单元测试与 `--self-test` 覆盖。

use crate::advanced::{bytes_to_hex, decoded_utf8_text, parse_hex_bytes, payload_bytes};
use crate::error::{BridgeError, Result};
use crate::json_util::{
    as_object, boolean_argument, bounded_integer, has_key, optional_field, parse_address,
};
use crate::protocol::{
    build_channel_request, channel_class, channel_response_has_payload, format_hex,
    format_hex_padded, trim_text, ChannelClass, ChannelResponse, HID_PAYLOAD_SIZE,
    MAX_CHANNEL_PAYLOAD, MAX_CHANNEL_REQUEST_BODY, MAX_DAP_BODY,
};
use serde_json::{json, Map, Value};

// ---- 只读诊断 Lua 脚本与模拟量通道表 ----

/// `device_info` 使用的只读 Lua 脚本（约 0.6 KiB，远小于 1005 字节上限）。
pub const DEVICE_INFO_SCRIPT: &str = "\
print(\"H7TOOL_DEV_BEGIN\")\n\
if get_hard_info then local h={get_hard_info()} for i=1,#h do print(\"hard_info_\"..(i-1)..\"=\"..tostring(h[i])) end end\n\
if get_tvcc then print(\"tvcc=\"..tostring(get_tvcc())) end\n\
if read_analog then for i=0,9 do print(\"analog_\"..i..\"=\"..tostring(read_analog(i))) end end\n\
if read_adc then for i=0,9 do print(\"adc_\"..i..\"=\"..tostring(read_adc(i))) end end\n\
if get_lua_stack_top then print(\"lua_stack_top=\"..tostring(get_lua_stack_top())) end\n\
print(\"H7TOOL_DEV_END\")\n";

/// `swd_status` 使用的只读 Lua 脚本；仅调用 `swd_CheckDAP` 与 `pg_swd` 的 RDP/RAP 读取。
pub const SWD_STATUS_SCRIPT: &str = "\
print(\"H7TOOL_SWD_BEGIN\")\n\
if pg_init then pg_init() end\n\
if swd_CheckDAP then local d={swd_CheckDAP()} for i=1,#d do print(\"dap_\"..(i-1)..\"=\"..tostring(d[i])) end end\n\
if pg_swd then\n\
local v,e=pg_swd(\"RDP\",0)\n\
print(\"rdp_value=\"..tostring(v))\n\
print(\"rdp_re=\"..tostring(e))\n\
local p,q=pg_swd(\"RAP\",0)\n\
print(\"rap_value=\"..tostring(p))\n\
print(\"rap_re=\"..tostring(q))\n\
end\n\
print(\"H7TOOL_SWD_END\")\n";

/// 与 `read_analog` 文档一致的 0..9 通道名称，用于解释 `analog` 数组。
const ANALOG_CHANNEL_NAMES: [&str; 10] = [
    "ch1_v",
    "ch2_v",
    "high_side_v",
    "high_side_a",
    "tvcc_v",
    "tvcc_a",
    "ntc_ohm",
    "external_power_v",
    "usb_5v",
    "current_4_20ma",
];

// ---- 诊断文本数值/错误行解析辅助 ----

/// 将 Lua 输出的数值文本转换为 JSON 数值；不是数字时保留原字符串。
///
/// 固件以 `tostring()` 输出 `17033.0`、`0.0005251033580862` 等浮点文本；
/// 整数值转换为 JSON 整数，其余保留有限浮点数，`inf`/`nan` 归为 `null`。
fn lua_numeric_value(text: &str) -> Value {
    match text.parse::<f64>() {
        Ok(number) if number.is_finite() => {
            if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_992.0 {
                json!(number as i64)
            } else {
                json!(number)
            }
        }
        Ok(_) => Value::Null,
        Err(_) => json!(text),
    }
}

/// 判断诊断文本行是否属于 Lua/固件错误行。
fn is_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("parameter error")
        || lower.starts_with("error :")
        || lower.contains("[string ")
        || lower.contains("function missing argument")
        || lower.contains("attempt to ")
}

// ---- device_info 输出解析 ----

/// 解析 `device_info` 原始诊断文本为结构化结果。
///
/// 返回 `{raw, format:"h7tool_device_info", data:{...}}`；`data.ok` 仅在无错误行
/// 且 `hard_info`、`tvcc_v`、10 路 `analog` 与 10 路 `adc` 全部存在时为真。
///
/// # Arguments
/// `raw` - 经 [`crate::hid::HidTransport::run_lua_script`] 获取的通道 0 诊断文本。
///
/// # Errors
/// 当前实现的关键字筛选不会失败，保留 `Result` 以便后续增加严格校验。
pub fn parse_device_info(raw: &str) -> Result<Value> {
    let mut hard_info: Vec<Value> = Vec::new();
    let mut analog: Vec<Value> = Vec::new();
    let mut adc: Vec<Value> = Vec::new();
    let mut tvcc: Option<Value> = None;
    let mut stack_top: Option<Value> = None;
    let mut errors: Vec<Value> = Vec::new();

    for line in raw.lines() {
        let line = trim_text(line);
        if line.is_empty() || line == "H7TOOL_DEV_BEGIN" || line == "H7TOOL_DEV_END" {
            continue;
        }
        if is_error_line(line) {
            errors.push(json!(line));
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = trim_text(key);
        let value = trim_text(value);
        if let Some(index) = key
            .strip_prefix("hard_info_")
            .and_then(|text| text.parse::<usize>().ok())
        {
            if index == hard_info.len() && hard_info.len() < 16 {
                hard_info.push(lua_numeric_value(value));
            }
        } else if let Some(index) = key
            .strip_prefix("analog_")
            .and_then(|text| text.parse::<usize>().ok())
        {
            if index == analog.len() && analog.len() < ANALOG_CHANNEL_NAMES.len() {
                analog.push(lua_numeric_value(value));
            }
        } else if let Some(index) = key
            .strip_prefix("adc_")
            .and_then(|text| text.parse::<usize>().ok())
        {
            if index == adc.len() && adc.len() < ANALOG_CHANNEL_NAMES.len() {
                adc.push(lua_numeric_value(value));
            }
        } else if key == "tvcc" {
            tvcc = Some(lua_numeric_value(value));
        } else if key == "lua_stack_top" {
            stack_top = Some(lua_numeric_value(value));
        }
    }

    let analog_complete = analog.len() == ANALOG_CHANNEL_NAMES.len();
    let adc_complete = adc.len() == ANALOG_CHANNEL_NAMES.len();
    let ok = errors.is_empty()
        && !hard_info.is_empty()
        && tvcc.is_some()
        && analog_complete
        && adc_complete;

    let mut data = Map::new();
    data.insert("ok".to_owned(), json!(ok));
    data.insert("hard_info".to_owned(), json!(hard_info));
    data.insert("tvcc_v".to_owned(), tvcc.unwrap_or(Value::Null));
    data.insert("analog".to_owned(), json!(analog));
    data.insert("adc".to_owned(), json!(adc));
    data.insert("analog_names".to_owned(), json!(ANALOG_CHANNEL_NAMES));
    data.insert("lua_stack_top".to_owned(), stack_top.unwrap_or(Value::Null));
    if !errors.is_empty() {
        data.insert("errors".to_owned(), json!(errors));
    }
    Ok(json!({
        "raw": raw,
        "format": "h7tool_device_info",
        "data": Value::Object(data),
    }))
}

// ---- swd_status 输出解析 ----

/// 提取 JSON 数值的 `u32` 视图（仅用于十六进制展示）。
fn value_as_u32(value: &Value) -> Option<u32> {
    let number = value.as_f64()?;
    if !number.is_finite() || number < 0.0 || number > f64::from(u32::MAX) || number.fract() != 0.0
    {
        return None;
    }
    Some(number as u32)
}

/// 解析 `swd_status` 原始诊断文本为结构化结果。
///
/// `dap_connected` 为首个 `swd_CheckDAP` 返回值既不是 `0xFFFFFFFF` 也不是 0 的
/// 启发式判定；`ok` 还要求 `pg_swd` 的 `re` 返回值均为 1（成功）。
///
/// # Arguments
/// `raw` - 经 `run_lua_script` 获取的通道 0 诊断文本。
///
/// # Errors
/// 当前实现不会失败，保留 `Result` 以匹配其他解析器签名。
pub fn parse_swd_status(raw: &str) -> Result<Value> {
    let mut dap: Vec<Value> = Vec::new();
    let mut rdp_value: Option<Value> = None;
    let mut rdp_re: Option<Value> = None;
    let mut rap_value: Option<Value> = None;
    let mut rap_re: Option<Value> = None;
    let mut errors: Vec<Value> = Vec::new();

    for line in raw.lines() {
        let line = trim_text(line);
        if line.is_empty() || line == "H7TOOL_SWD_BEGIN" || line == "H7TOOL_SWD_END" {
            continue;
        }
        if is_error_line(line) {
            errors.push(json!(line));
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = trim_text(key);
        let value = trim_text(value);
        if let Some(index) = key
            .strip_prefix("dap_")
            .and_then(|text| text.parse::<usize>().ok())
        {
            if index == dap.len() && dap.len() < 8 {
                dap.push(lua_numeric_value(value));
            }
        } else if key == "rdp_value" {
            rdp_value = Some(lua_numeric_value(value));
        } else if key == "rdp_re" {
            rdp_re = Some(lua_numeric_value(value));
        } else if key == "rap_value" {
            rap_value = Some(lua_numeric_value(value));
        } else if key == "rap_re" {
            rap_re = Some(lua_numeric_value(value));
        }
    }

    let dap_code = dap.first().and_then(value_as_u32);
    let dap_connected = matches!(dap_code, Some(code) if code != 0 && code != 0xFFFF_FFFF);
    let flag_is_one = |flag: &Option<Value>| flag.as_ref().and_then(Value::as_i64) == Some(1);
    let rdp_ok = flag_is_one(&rdp_re);
    let rap_ok = flag_is_one(&rap_re);
    let ok = errors.is_empty() && dap_connected && rdp_ok && rap_ok;

    let rdp_value_hex = rdp_value
        .as_ref()
        .and_then(value_as_u32)
        .map(|code| json!(format_hex(u64::from(code))))
        .unwrap_or(Value::Null);
    let rap_value_hex = rap_value
        .as_ref()
        .and_then(value_as_u32)
        .map(|code| json!(format_hex(u64::from(code))))
        .unwrap_or(Value::Null);

    let mut data = Map::new();
    data.insert("ok".to_owned(), json!(ok));
    data.insert("dap_connected".to_owned(), json!(dap_connected));
    data.insert(
        "dap_code_hex".to_owned(),
        dap_code
            .map(|code| json!(format_hex_padded(u64::from(code), 8)))
            .unwrap_or(Value::Null),
    );
    data.insert("dap".to_owned(), json!(dap));
    data.insert("rdp_value".to_owned(), rdp_value.unwrap_or(Value::Null));
    data.insert("rdp_value_hex".to_owned(), rdp_value_hex);
    data.insert("rdp_re".to_owned(), rdp_re.unwrap_or(Value::Null));
    data.insert("rap_value".to_owned(), rap_value.unwrap_or(Value::Null));
    data.insert("rap_value_hex".to_owned(), rap_value_hex);
    data.insert("rap_re".to_owned(), rap_re.unwrap_or(Value::Null));
    if !errors.is_empty() {
        data.insert("errors".to_owned(), json!(errors));
    }
    Ok(json!({
        "raw": raw,
        "format": "h7tool_swd_status",
        "data": Value::Object(data),
    }))
}

// ---- function 0x66 通道事务计划、执行结果与参数辅助 ----

/// 已校验的 function 0x66 通道事务计划。
#[derive(Debug, Clone)]
pub struct ChannelPlan {
    /// 通道号。
    pub channel: u16,
    /// 通道类别。
    pub class: ChannelClass,
    /// 主机地址 cookie。
    pub field_a: u32,
    /// 帧头声明的长度字段。
    pub length: u32,
    /// 内联 body 字节数。
    pub body_len: usize,
    /// 等待响应的超时（毫秒）。
    pub timeout_ms: i32,
    /// 完整请求帧（含 CRC）。
    pub frame: Vec<u8>,
    /// 是否只做干跑而不打开设备。
    pub dry_run: bool,
}

impl ChannelPlan {
    /// 构造 dry-run 输出对象（含完整请求帧十六进制）。
    pub fn dry_run_json(&self) -> Value {
        json!({
            "dry_run": true,
            "tool": "channel_transact",
            "channel": format_hex_padded(u64::from(self.channel), 4),
            "channel_class": self.class.name(),
            "field_a": format_hex(u64::from(self.field_a)),
            "length": self.length,
            "body_bytes": self.body_len,
            "timeout_ms": self.timeout_ms,
            "frame_bytes": self.frame.len(),
            "frame_hex": bytes_to_hex(&self.frame),
        })
    }
}

/// 校验 `channel_transact` 参数并构造请求帧。
///
/// 依次校验参数对象、通道号、通道是否支持响应分帧、`field_a` 与长度范围，
/// 再解析 body（文本或十六进制二选一），最后调用
/// [`crate::protocol::build_channel_request`] 生成带 CRC 的请求帧。
///
/// # Arguments
/// `arguments` - MCP 工具参数对象。
/// `base_timeout_ms` - 配置中的默认超时，`timeout_ms` 缺省时使用。
///
/// # Errors
/// 通道未知或响应分帧未文档化、body 与长度冲突、DAP body 超限、
/// 请求帧超过单条 HID 报告或参数类型/范围非法时返回 `BridgeError`。
pub fn channel_plan(arguments: &Value, base_timeout_ms: i32) -> Result<ChannelPlan> {
    as_object(arguments)?;
    let channel = bounded_integer(arguments, "channel", 0, 0, 0xFFFF)? as u16;
    let class = channel_class(channel);
    if class == ChannelClass::Unknown {
        return Err(BridgeError::new(format!(
            "Unsupported function 0x66 channel: 0x{channel:04X}"
        )));
    }
    if channel_response_has_payload(channel).is_none() {
        return Err(BridgeError::new(format!(
            "Channel 0x{channel:04X} has no documented response framing"
        )));
    }
    let field_a = match optional_field(arguments, "field_a")? {
        Some(value) => parse_address(value)?,
        None => 0,
    };
    let body_limit = if class == ChannelClass::DapExchange {
        MAX_DAP_BODY
    } else {
        MAX_CHANNEL_REQUEST_BODY
    };
    let body = payload_bytes(arguments, "body_text", "body_hex", body_limit)?;
    let has_length = has_key(arguments, "length");
    let length = bounded_integer(
        arguments,
        "length",
        body.len() as i32,
        0,
        MAX_CHANNEL_PAYLOAD as i32,
    )? as u32;
    if class.accepts_request_body() {
        if has_length && length as usize != body.len() {
            return Err(BridgeError::new(
                "length must equal the inline body size for upload/DAP channels",
            ));
        }
    } else if !body.is_empty() {
        return Err(BridgeError::new(
            "This function 0x66 channel does not accept an inline body",
        ));
    }
    let frame = build_channel_request(channel, field_a, length, &body)?;
    if frame.len() > HID_PAYLOAD_SIZE {
        return Err(BridgeError::new(
            "Function 0x66 request exceeds one 1024-byte HID payload",
        ));
    }
    let timeout_ms = bounded_integer(arguments, "timeout_ms", base_timeout_ms, 100, 60000)?;
    let dry_run = boolean_argument(arguments, "dry_run", false)?;
    Ok(ChannelPlan {
        channel,
        class,
        field_a,
        length,
        body_len: body.len(),
        timeout_ms,
        frame,
        dry_run,
    })
}

/// 将通道响应整理为 MCP 结果对象；`ok` 等价于状态字节为 0。
///
/// 同时回显请求计划、响应帧头字段、payload 的十六进制/文本/字节数组，
/// 以及 `field_a` 是否匹配，便于在真机上核对固件行为。
///
/// # Arguments
/// `plan` - 已构造的请求计划。
/// `response` - [`crate::hid::HidTransport::channel_transact`] 解析出的响应。
pub fn channel_result(plan: &ChannelPlan, response: &ChannelResponse) -> Value {
    let payload = &response.payload;
    let byte_strings: Vec<Value> = payload
        .iter()
        .map(|byte| json!(format!("{byte:02X}")))
        .collect();
    json!({
        "transport": "h7tool_hid/function_66_channel",
        "channel": format_hex_padded(u64::from(plan.channel), 4),
        "channel_class": plan.class.name(),
        "request": {
            "field_a": format_hex(u64::from(plan.field_a)),
            "length": plan.length,
            "frame_bytes": plan.frame.len(),
            "frame_hex": bytes_to_hex(&plan.frame),
        },
        "response": {
            "channel": format_hex_padded(u64::from(response.channel), 4),
            "field_a": format_hex(u64::from(response.field_a)),
            "field_a_match": response.field_a == plan.field_a,
            "declared_length": response.declared_length,
            "status": response.status,
            "status_hex": format_hex_padded(u64::from(response.status), 2),
            "payload_len": payload.len(),
            "payload_hex": bytes_to_hex(payload),
            "payload_text": decoded_utf8_text(payload),
            "payload_bytes": byte_strings,
        },
        "ok": response.status == 0,
        "note": "Function 0x66 framing is derived from PC 2.3.4 static analysis; only channel 0x300 (DAP console exchange) was live-verified on V2.34, other channel semantics remain unverified.",
    })
}

/// 供测试与诊断复用，按给定十六进制文本解析通道 body。
pub fn channel_body_from_hex(text: &str) -> Result<Vec<u8>> {
    parse_hex_bytes(text)
}

/// 校验 Lua 探针脚本长度不超过单报告 0x64 帧限制（供回归测试使用）。
pub fn lua_script_fits_report(script: &str) -> bool {
    script.len() + 19 <= HID_PAYLOAD_SIZE
}
