//! MCP JSON-RPC 服务、工具分派与 stdio 帧循环。
//!
//! 协议错误（格式错误、未知方法、非法参数）使用 JSON-RPC `error` 应答；
//! 工具执行期间的预期错误转换为 `result.isError=true` 的 text content。
//! 不常驻打开硬件，按调用创建 HID 会话；`dry_run` 与参数校验失败时绝不打开设备。

use crate::advanced::{self, LuaRequest};
use crate::error::{BridgeError, Result};
use crate::firmware;
use crate::hid::HidTransport;
use crate::json_util::{
    address_or_default, as_object, boolean_argument, bounded_integer, config_string, object_field,
    optional_field, optional_section, parse_address,
};
use crate::protocol::{
    format_hex, format_hex_padded, memory_read_script, parse_memory_output, trim_text,
};
use crate::schemas::tool_definitions;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::Mutex;

/// 外部协议保持的服务器名称与版本。
pub const SERVER_NAME: &str = "h7tool-mcp-cpp";
/// 外部协议保持的版本号。
pub const SERVER_VERSION: &str = "0.3.0";
/// 单条 MCP 消息最大字节数。
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

const MEASUREMENT_NAMES: [&str; 10] = [
    "ch1_v",
    "ch2_v",
    "high_side_v",
    "high_side_a",
    "tvcc_v",
    "tvcc_a",
    "ntc_ohm",
    "ntc_c",
    "usb_5v",
    "external_power_v",
];

/// 检查工具名存在、必填字段齐全且无未知参数。
///
/// 仅做 schema 级的存在性/未知键检查；类型、取值范围和跨字段约束由各工具
/// 生成器与执行分支在打开设备前进一步验证。
///
/// # Arguments
/// `name` - MCP 工具名（snake_case）。
/// `arguments` - 客户端传入的参数对象。
///
/// # Errors
/// 未知工具、参数不是对象、缺少必填字段或出现未声明字段时返回 `BridgeError`。
pub fn validate_tool_arguments(name: &str, arguments: &Value) -> Result<()> {
    let args = as_object(arguments)?;
    let definitions = tool_definitions()?;
    for tool in &definitions {
        if tool.get("name").and_then(Value::as_str) != Some(name) {
            continue;
        }
        let schema = tool
            .get("inputSchema")
            .ok_or_else(|| BridgeError::new("Tool schema missing inputSchema"))?;
        let properties = schema
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| BridgeError::new("Tool schema missing properties"))?;
        let required = schema.get("required").and_then(Value::as_array);
        if let Some(required) = required {
            for item in required {
                let key = item
                    .as_str()
                    .ok_or_else(|| BridgeError::new("Invalid required field in schema"))?;
                if !args.contains_key(key) {
                    return Err(BridgeError::new(format!(
                        "Missing required argument: {key}"
                    )));
                }
            }
        }
        for key in args.keys() {
            if !properties.contains_key(key) {
                return Err(BridgeError::new(format!("Unknown argument: {key}")));
            }
        }
        return Ok(());
    }
    Err(BridgeError::new(format!("Unknown tool: {name}")))
}

/// 持有配置的 MCP 工具服务；按调用创建会话，不常驻打开硬件。
pub struct H7ToolMcpServer {
    /// 配置快照；工具调用期间不修改。
    config: Value,
    /// 用于 `bridge_status` 显示的配置路径。
    config_path: PathBuf,
}

impl H7ToolMcpServer {
    /// 保存配置与路径，确认适配器类型为 `h7tool_hid`。
    pub fn new(config: Value, config_path: PathBuf) -> Result<Self> {
        if !config.is_object() {
            return Err(BridgeError::new("Config root must be an object"));
        }
        let adapter = optional_section(&config, "adapter")?;
        if config_string(adapter, "type", "h7tool_hid")? != "h7tool_hid" {
            return Err(BridgeError::new(
                "This version supports adapter.type=h7tool_hid",
            ));
        }
        Ok(Self {
            config,
            config_path,
        })
    }

    /// 执行核心或高级 MCP 工具，统一处理参数、延迟传输与结果封装。
    ///
    /// # Errors
    /// 参数错误或硬件错误时返回 `BridgeError`，由上层转为 `isError=true`。
    pub fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value> {
        as_object(arguments)?;
        validate_tool_arguments(name, arguments)?;

        // ---------------------------------------------------------------
        // 分支 A 处理 bridge_status，只枚举 HID 接口而不打开通信会话
        // ---------------------------------------------------------------
        if name == "bridge_status" {
            return Ok(json!({
                "server": { "name": SERVER_NAME, "version": SERVER_VERSION },
                "adapter": "h7tool_hid",
                "config_path": self.config_path.to_string_lossy(),
                "h7tool_hid_devices": crate::hid::hid_device_list(&self.config)?,
            }));
        }

        // ---------------------------------------------------------------
        // 分支 B 处理固件 V2.34 只读 Lua API（device_info / swd_status）
        // 每次调用新建 HID 会话，脚本只包含只读函数。
        // ---------------------------------------------------------------
        if name == "device_info" || name == "swd_status" {
            let adapter = optional_section(&self.config, "adapter")?;
            let timeout_ms = bounded_integer(adapter, "timeout_ms", 8000, 100, 60000)?;
            let transport = HidTransport::new(&self.config)?;
            let (script, begin, end, label) = if name == "device_info" {
                (
                    firmware::DEVICE_INFO_SCRIPT,
                    "H7TOOL_DEV_BEGIN",
                    "H7TOOL_DEV_END",
                    "generated/device_info.lua",
                )
            } else {
                (
                    firmware::SWD_STATUS_SCRIPT,
                    "H7TOOL_SWD_BEGIN",
                    "H7TOOL_SWD_END",
                    "generated/swd_status.lua",
                )
            };
            let raw = transport.run_lua_script(script, begin, end, timeout_ms)?;
            let result = if name == "device_info" {
                firmware::parse_device_info(&raw)?
            } else {
                firmware::parse_swd_status(&raw)?
            };
            return Ok(json!({
                "transport": "h7tool_hid/function_64_lua + function_61_print_poll",
                "script": label,
                "result": result,
            }));
        }

        // ---------------------------------------------------------------
        // 分支 C 处理 function 0x66 数据通道
        // dry_run 在打开 HID 之前返回编码后的请求帧；其余情况执行单次事务。
        // ---------------------------------------------------------------
        if name == "channel_transact" {
            let adapter = optional_section(&self.config, "adapter")?;
            let base_timeout = bounded_integer(adapter, "timeout_ms", 8000, 100, 60000)?;
            let plan = firmware::channel_plan(arguments, base_timeout)?;
            if plan.dry_run {
                return Ok(plan.dry_run_json());
            }
            let transport = HidTransport::new(&self.config)?;
            let response = transport.channel_transact(&plan.frame, plan.timeout_ms)?;
            return Ok(firmware::channel_result(&plan, &response));
        }

        // ---------------------------------------------------------------
        // 分支 D 处理高级总线与 RTT（Lua 0x64 + 0x61 兼容路径）
        // 共享延迟创建的传输会话；dry_run 绝不打开 HID。
        // ---------------------------------------------------------------
        if matches!(
            name,
            "uart_transact" | "can_transact" | "i2c_transact" | "spi_transact" | "rtt_read"
        ) {
            let adapter = optional_section(&self.config, "adapter")?;
            let timeout_ms = bounded_integer(adapter, "timeout_ms", 8000, 100, 60000)?;
            let transport: Mutex<Option<HidTransport>> = Mutex::new(None);
            let run_lua = |request: &LuaRequest| -> Result<String> {
                let mut slot = transport
                    .lock()
                    .map_err(|_| BridgeError::new("HID transport lock poisoned"))?;
                if slot.is_none() {
                    *slot = Some(HidTransport::new(&self.config)?);
                }
                let active = slot
                    .as_ref()
                    .ok_or_else(|| BridgeError::new("HID transport unavailable"))?;
                active.run_lua_script(
                    &request.script,
                    &request.begin_marker,
                    &request.end_marker,
                    request.timeout_ms,
                )
            };
            let read_memory = |target_address: u32, length: i32| -> Result<Vec<u8>> {
                let request = LuaRequest {
                    script: memory_read_script(target_address, length),
                    begin_marker: "H7TOOL_MEM_BEGIN".to_owned(),
                    end_marker: "H7TOOL_MEM_END".to_owned(),
                    script_label: "generated/read_memory.lua".to_owned(),
                    timeout_ms,
                };
                let raw = run_lua(&request)?;
                let parsed = parse_memory_output(&raw, target_address, length)?;
                let ok = parsed
                    .get("data")
                    .and_then(|data| data.get("ok"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !ok {
                    return Err(BridgeError::new("RTT target memory read failed"));
                }
                let hex = parsed
                    .get("data")
                    .and_then(|data| data.get("data_hex"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| BridgeError::new("RTT memory read missing data_hex"))?;
                advanced::parse_hex_bytes(hex)
            };

            if name == "rtt_read" {
                return advanced::read_rtt(arguments, &self.config, &run_lua, &read_memory);
            }
            let request = advanced::transaction_request(name, arguments, timeout_ms)?;
            if boolean_argument(arguments, "dry_run", false)? {
                return Ok(json!({
                    "dry_run": true,
                    "tool": name,
                    "script": request.script,
                    "script_bytes": request.script.len(),
                    "timeout_ms": request.timeout_ms,
                }));
            }
            return advanced::transaction_result(name, &request, &run_lua(&request)?);
        }

        // ---------------------------------------------------------------
        // 分支 E 处理其余核心工具（tool_status / tool_registers / read_memory /
        // target_probe / target_identity），均需打开 HID 会话。
        // ---------------------------------------------------------------
        if !matches!(
            name,
            "tool_status" | "tool_registers" | "read_memory" | "target_probe" | "target_identity"
        ) {
            return Err(BridgeError::new(format!("Unknown tool: {name}")));
        }
        let adapter = optional_section(&self.config, "adapter")?;
        let unit = bounded_integer(adapter, "unit_id", 1, 0, 255)?;

        // tool_registers 读取指定范围的保持寄存器（function 0x03）。
        if name == "tool_registers" {
            let address = parse_address(object_field(arguments, "address")?)?;
            if address > 65535 {
                return Err(BridgeError::new("Register address must be 16 bit"));
            }
            let count = bounded_integer(arguments, "count", 1, 1, 60)?;
            let transport = HidTransport::new(&self.config)?;
            let values = transport.read_holding_registers(address as i32, count, unit)?;
            let values_hex: Vec<Value> = values
                .iter()
                .map(|value| json!(format_hex_padded(u64::from(*value as u32), 4)))
                .collect();
            return Ok(json!({
                "transport": "h7tool_hid/function_03/read_holding_registers",
                "address": format_hex_padded(u64::from(address), 4),
                "count": count,
                "values_u16": values,
                "values_hex": values_hex,
            }));
        }

        // tool_status 中 0..12 为身份寄存器，12..32 为 20 个模拟量寄存器。
        if name == "tool_status" {
            let transport = HidTransport::new(&self.config)?;
            let identity = transport.read_holding_registers(0, 12, unit)?;
            let analog = transport.read_holding_registers(12, 20, unit)?;
            let mut measurements: Map<String, Value> = Map::new();
            // 每两个 16 位寄存器拼成一个 big-endian 32 位 IEEE754 浮点数；非有限值输出 null。
            for (index, measurement_name) in MEASUREMENT_NAMES.iter().enumerate() {
                let high = *analog
                    .get(2 * index)
                    .ok_or_else(|| BridgeError::new("Truncated measurement registers"))?;
                let low = *analog
                    .get(2 * index + 1)
                    .ok_or_else(|| BridgeError::new("Truncated measurement registers"))?;
                let bits = ((high as u32) << 16) | (low as u32);
                let value = f32::from_bits(bits);
                measurements.insert(
                    (*measurement_name).to_owned(),
                    if value.is_finite() {
                        json!(value)
                    } else {
                        Value::Null
                    },
                );
            }
            let get_id = |index: usize| -> Result<i32> {
                identity
                    .get(index)
                    .copied()
                    .ok_or_else(|| BridgeError::new("Truncated identity registers"))
            };
            // UID 由前 6 个寄存器两两配对组成，随后依次是硬件型号、固件版本与 GPIO 状态。
            let mut uid = String::new();
            for i in (0..6).step_by(2) {
                uid.push_str(&format!("{:04X}{:04X}", get_id(i + 1)?, get_id(i)?));
            }
            let hardware_model = get_id(6)?;
            let app_version_raw = get_id(7)?;
            // 固件版本采用 BCD 风格编码，高字节为主版本，低字节高/低半字节为次版本与修订号。
            let app_version = format!(
                "{}.{}{}",
                app_version_raw >> 8,
                (app_version_raw & 255) >> 4,
                app_version_raw & 15
            );
            let gpio_inputs = ((get_id(8)? as u32) << 16) | (get_id(9)? as u32);
            let gpio_outputs = ((get_id(10)? as u32) << 16) | (get_id(11)? as u32);
            let data = json!({
                "register_map": "V2.34 verified (V2.33 register layout); verify semantics for other firmware",
                "device_id_hex": uid,
                "hardware_model": hardware_model,
                "app_version_raw": format_hex_padded(u64::from(app_version_raw as u32), 4),
                "app_version": app_version,
                "gpio_inputs_bits": format_hex(u64::from(gpio_inputs)),
                "gpio_outputs_bits": format_hex(u64::from(gpio_outputs)),
                "measurements": measurements,
            });
            return Ok(json!({
                "transport": "h7tool_hid/function_03/read_holding_registers",
                "data": data,
            }));
        }

        // read_memory 生成 pg_init/pg_read_mem 诊断脚本，经 0x64 上传并由 0x61 回收文本。
        if name == "read_memory" {
            let address = parse_address(object_field(arguments, "address")?)?;
            let limits = optional_section(&self.config, "limits")?;
            let max_length = bounded_integer(limits, "max_read_memory_bytes", 1024, 1, 65536)?;
            let length = bounded_integer(arguments, "length", 1, 1, max_length)?;
            if u64::from(address) + u64::from(length as u32) > 0x1_0000_0000 {
                return Err(BridgeError::new(
                    "Memory range exceeds 32-bit address space",
                ));
            }
            let transport = HidTransport::new(&self.config)?;
            let raw = transport.run_lua_script(
                &memory_read_script(address, length),
                "H7TOOL_MEM_BEGIN",
                "H7TOOL_MEM_END",
                0,
            )?;
            return Ok(json!({
                "transport": "h7tool_hid/function_64_lua + function_61_print_poll",
                "script": "generated/read_memory.lua",
                "result": parse_memory_output(&raw, address, length)?,
            }));
        }

        // ---------------------------------------------------------------
        // target_probe 与 target_identity 共用同一目标探测脚本，读取配置的
        // IDCODE / CPUID / UID，并根据返回值启发式推断是否已连接目标。
        // ---------------------------------------------------------------
        let target = optional_section(&self.config, "target")?;
        let idcode_address = address_or_default(target, "idcode_address", "0x5C001000")?;
        let cpuid_address = address_or_default(target, "cpuid_address", "0xE000ED00")?;
        let uid_address = address_or_default(target, "uid_address", "0x1FF1E800")?;
        let uid_length = bounded_integer(target, "uid_length", 12, 1, 32)?;
        if u64::from(uid_address) + u64::from(uid_length as u32) > 0x1_0000_0000
            || idcode_address > 0xFFFFFFFC
            || cpuid_address > 0xFFFFFFFC
        {
            return Err(BridgeError::new("Target probe range exceeds address space"));
        }
        let script = format!(
            "print(\"H7TOOL_TARGET_BEGIN\")\n\
if pg_init then local r=pg_init() print(\"pg_init=\"..tostring(r)) end\n\
local function word(k,a)\n\
 local ok,b=pg_read_mem(a,4)\n\
 if ok==1 and b and #b==4 then\n\
  local v=string.byte(b,1)+string.byte(b,2)*256+string.byte(b,3)*65536+string.byte(b,4)*16777216\n\
  print(string.format(\"%s=0x%08X\",k,v))\n\
 else print(k..\"=unavailable\") end\n\
end\n\
word(\"idcode\",{})\nword(\"cpuid\",{})\n\
local ok,b=pg_read_mem({}, {})\n\
print(\"uid_read=\"..ok)\n\
if ok==1 and b then\n\
 local r=\"\"\n\
 for i=1,#b do r=r..string.format(\"%02X \",string.byte(b,i)) end\n\
 print(\"uid=\"..r)\n\
end\n\
print(\"H7TOOL_TARGET_END\")\n",
            format_hex(u64::from(idcode_address)),
            format_hex(u64::from(cpuid_address)),
            format_hex(u64::from(uid_address)),
            uid_length
        );
        let transport = HidTransport::new(&self.config)?;
        let raw =
            transport.run_lua_script(&script, "H7TOOL_TARGET_BEGIN", "H7TOOL_TARGET_END", 0)?;
        let mut data = json!({
            "family": config_string(target, "family", "STM32H7")?,
            "uid_address": format_hex(u64::from(uid_address)),
            "uid_length": uid_length,
        });
        for line in raw.lines() {
            let Some((before, after)) = line.split_once('=') else {
                continue;
            };
            let key = trim_text(before);
            let value = trim_text(after);
            if matches!(key, "idcode" | "cpuid" | "pg_init") {
                if let Some(map) = data.as_object_mut() {
                    map.insert(key.to_owned(), json!(value));
                }
            } else if key == "uid_read" {
                let flag = value
                    .parse::<f64>()
                    .map(|number| i32::from(number == 1.0))
                    .unwrap_or(0);
                if let Some(map) = data.as_object_mut() {
                    map.insert(key.to_owned(), json!(flag));
                }
            } else if key == "uid" {
                let byte_strings: Vec<Value> =
                    value.split_whitespace().map(|token| json!(token)).collect();
                if let Some(map) = data.as_object_mut() {
                    map.insert("uid_hex".to_owned(), json!(value));
                    map.insert("uid_bytes".to_owned(), json!(byte_strings));
                }
            }
        }
        let mut connected = data.get("uid_read").and_then(Value::as_i64) == Some(1);
        for key in ["idcode", "cpuid"] {
            if let Some(value) = data.get(key).and_then(Value::as_str) {
                if value.len() == 10 && value != "0x00000000" && value != "0xFFFFFFFF" {
                    connected = true;
                }
            }
        }
        if let Some(map) = data.as_object_mut() {
            map.insert("connected".to_owned(), json!(connected));
        }
        Ok(json!({
            "transport": "h7tool_hid/function_64_lua + function_61_print_poll",
            "script": "generated/target_probe.lua",
            "result": {
                "raw": raw,
                "format": "h7tool_target_probe",
                "data": data
            }
        }))
    }
}

/// 包装 MCP text content，保持内嵌 JSON 可解析。
pub fn tool_result(data: &Value, error: bool) -> Value {
    let text = match serde_json::to_string(data) {
        Ok(text) => text,
        Err(_) => "{}".to_owned(),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": error
    })
}

/// 创建标准 JSON-RPC 错误应答。
pub fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// 分派 `initialize` / `ping` / `tools` 请求；合法通知返回 `None`。
///
/// 工具异常转换为 `isError=true`，协议格式错误使用 JSON-RPC `error`。
pub fn dispatch_request(server: &H7ToolMcpServer, request: &Value) -> Option<Value> {
    let request_id = match request.as_object().and_then(|map| map.get("id")) {
        Some(id) => id.clone(),
        None => Value::Null,
    };
    let valid_envelope = request.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && request.get("method").and_then(Value::as_str).is_some();
    if !valid_envelope {
        return Some(json_rpc_error(request_id, -32600, "Invalid Request"));
    }
    let id = request.get("id")?.clone();
    if !id.is_null() && !id.is_string() && !id.is_i64() && !id.is_u64() {
        return Some(json_rpc_error(Value::Null, -32600, "Invalid request id"));
    }
    let method = match request.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => return Some(json_rpc_error(id, -32600, "Invalid Request")),
    };
    let empty_params = Value::Object(Map::new());
    let params = match optional_field(request, "params") {
        Ok(Some(value)) => value,
        Ok(None) => &empty_params,
        Err(_) => return Some(json_rpc_error(id, -32602, "params must be an object")),
    };
    if !params.is_object() {
        return Some(json_rpc_error(id, -32602, "params must be an object"));
    }

    let result = match method {
        "initialize" => {
            let mut version = config_string(params, "protocolVersion", "2024-11-05")
                .unwrap_or("2024-11-05")
                .to_owned();
            if !matches!(version.as_str(), "2024-11-05" | "2025-03-26" | "2025-06-18") {
                version = "2024-11-05".to_owned();
            }
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
            })
        }
        "ping" => json!({}),
        "tools/list" => match tool_definitions() {
            Ok(tools) => json!({ "tools": tools }),
            Err(err) => return Some(json_rpc_error(id, -32602, err.message())),
        },
        "tools/call" => {
            let invalid_call = || {
                json_rpc_error(
                    id.clone(),
                    -32602,
                    "tools/call requires string name and object arguments",
                )
            };
            let name = match optional_field(params, "name") {
                Ok(Some(value)) => match value.as_str() {
                    Some(name) => name,
                    None => return Some(invalid_call()),
                },
                _ => return Some(invalid_call()),
            };
            let arguments = match optional_field(params, "arguments") {
                Ok(Some(value)) if value.is_object() => value.clone(),
                Ok(Some(_)) => return Some(invalid_call()),
                Ok(None) => Value::Object(Map::new()),
                Err(_) => return Some(invalid_call()),
            };
            match server.call_tool(name, &arguments) {
                Ok(data) => tool_result(&data, false),
                Err(err) => tool_result(&json!({ "error": err.message() }), true),
            }
        }
        _ => {
            return Some(json_rpc_error(
                id,
                -32601,
                &format!("Method not found: {method}"),
            ))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// 同步处理逐行 JSON 或 `Content-Length` MCP 消息。
///
/// 帧长度按 UTF-8 字节计算，单条消息最多 1 MiB；正常 EOF 返回 `Ok(())`。
pub fn serve_stdio(server: &H7ToolMcpServer) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        if trim_text(&line).is_empty() {
            continue;
        }
        let (framed, body) = match parse_incoming_message(&line, &mut reader) {
            Ok(pair) => pair,
            Err(err) => {
                let framing = is_content_length_header(&line);
                write_response(
                    &mut writer,
                    json_rpc_error(Value::Null, -32700, err.message()),
                    framing,
                )?;
                continue;
            }
        };
        let response = match serde_json::from_str::<Value>(&body) {
            Ok(parsed) => dispatch_request(server, &parsed),
            Err(_) => Some(json_rpc_error(Value::Null, -32700, "Parse error")),
        };
        if let Some(response) = response {
            write_response(&mut writer, response, framed)?;
        }
    }
    Ok(())
}

/// 判断首行是否为 `Content-Length` 帧头（大小写不敏感）。
fn is_content_length_header(first_line: &str) -> bool {
    first_line
        .split_once(':')
        .map(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .unwrap_or(false)
}

/// 解析首行并按需读取 `Content-Length` 帧体。
fn parse_incoming_message<R: BufRead>(first_line: &str, reader: &mut R) -> Result<(bool, String)> {
    if !is_content_length_header(first_line) {
        return Ok((false, first_line.to_owned()));
    }
    let (_, header_value) = first_line
        .split_once(':')
        .ok_or_else(|| BridgeError::new("Invalid MCP header"))?;
    let length_text = trim_text(header_value);
    if length_text.is_empty() || !length_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BridgeError::new("Invalid Content-Length"));
    }
    let length: usize = length_text
        .parse()
        .map_err(|_| BridgeError::new("Invalid Content-Length"))?;
    if length > MAX_MESSAGE_BYTES {
        return Err(BridgeError::new("Message exceeds 1 MiB"));
    }
    // 跳过其余头部行，直到空行分隔符。
    let mut separator = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        if trim_text(&header).is_empty() {
            separator = true;
            break;
        }
    }
    if !separator {
        return Err(BridgeError::new("Missing header separator"));
    }
    let mut buffer = vec![0u8; length];
    reader
        .read_exact(&mut buffer)
        .map_err(|_| BridgeError::new("Truncated framed message"))?;
    if buffer.len() > MAX_MESSAGE_BYTES {
        return Err(BridgeError::new("Message exceeds 1 MiB"));
    }
    Ok((true, String::from_utf8_lossy(&buffer).into_owned()))
}

/// 写出一条 MCP 响应，按输入形式决定是否添加 `Content-Length` 头。
fn write_response<W: Write>(writer: &mut W, response: Value, framed: bool) -> Result<()> {
    let text = serde_json::to_string(&response)?;
    if framed {
        write!(writer, "Content-Length: {}\r\n\r\n", text.len())?;
        writer.write_all(text.as_bytes())?;
    } else {
        writeln!(writer, "{text}")?;
    }
    writer.flush()?;
    Ok(())
}
