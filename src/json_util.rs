//! JSON 参数读取与范围校验。
//!
//! `serde_json::Value` 的 `value["key"]` 索引在键缺失或值非对象时会 panic，
//! 因此本模块只暴露基于 `get` / `as_object` 的安全读取函数，并统一拒绝
//! 布尔冒充整数、浮点冒充整数、负数溢出以及超长十六进制字符串。

use crate::error::{BridgeError, Result};
use serde_json::{Map, Value};

// ---- 对象与字段的安全读取 ----

/// 将 JSON 值视为对象，否则返回参数错误。
///
/// # Arguments
/// `value` - 待检查的 JSON 值；通常是客户端参数对象或配置段。
///
/// # Errors
/// 值不是 JSON object 时返回 `BridgeError`。
pub fn as_object(value: &Value) -> Result<&Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| BridgeError::new("expected a JSON object"))
}

/// 读取对象中必须存在的字段，不做下标索引。
pub fn object_field<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    let map = as_object(value)?;
    map.get(key)
        .ok_or_else(|| BridgeError::new(format!("Missing required argument: {key}")))
}

/// 安全判断 JSON 对象是否包含给定键；非对象一律返回 `false`。
pub fn has_key(value: &Value, key: &str) -> bool {
    value
        .as_object()
        .map(|map| map.contains_key(key))
        .unwrap_or(false)
}

/// 读取可选字段；对象合法但键缺失时返回 `None`。
pub fn optional_field<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    Ok(as_object(value)?.get(key))
}

/// 读取配置中的可选对象分段；缺失时返回一个共享的空对象。
///
/// 用于 `adapter` / `limits` / `target` / `rtt` 等配置段，避免临时值生命周期问题。
pub fn optional_section<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let empty = EMPTY.get_or_init(|| Value::Object(Map::new()));
    match optional_field(value, key)? {
        Some(field) if field.is_object() => Ok(field),
        Some(_) => Err(BridgeError::new(format!("{key} must be an object"))),
        None => Ok(empty),
    }
}

/// 读取带闭区间约束的 JSON 整数，拒绝布尔与浮点值。
///
/// # Arguments
/// `value` - 参数对象。
/// `key` - 外部协议字段名。
/// `default_value` - 字段缺省时的返回值。
/// `minimum` / `maximum` - 允许的闭区间。
///
/// # Errors
/// 对象类型错误、字段非整数或超出 `[minimum, maximum]` 时返回 `BridgeError`。
pub fn bounded_integer(
    value: &Value,
    key: &str,
    default_value: i32,
    minimum: i32,
    maximum: i32,
) -> Result<i32> {
    let map = as_object(value)?;
    let parsed = match map.get(key) {
        None => default_value,
        Some(field) => {
            // serde_json 将 boolean 单独表示，as_i64 自然返回 None。
            let as_int = field.as_i64().ok_or_else(|| {
                BridgeError::new(format!("{key} must be an integer in {minimum}..{maximum}"))
            })?;
            i32::try_from(as_int)
                .map_err(|_| BridgeError::new(format!("{key} must be {minimum}..{maximum}")))?
        }
    };
    if parsed < minimum || parsed > maximum {
        return Err(BridgeError::new(format!(
            "{key} must be {minimum}..{maximum}"
        )));
    }
    Ok(parsed)
}

/// 读取配置或参数中的字符串字段，缺省时使用默认值。
pub fn config_string<'a>(value: &'a Value, key: &str, default_value: &'a str) -> Result<&'a str> {
    match optional_field(value, key)? {
        None => Ok(default_value),
        Some(field) => field
            .as_str()
            .ok_or_else(|| BridgeError::new(format!("{key} must be a string"))),
    }
}

/// 读取严格布尔参数，避免字符串 `"false"` 被当作真值。
pub fn boolean_argument(value: &Value, key: &str, default_value: bool) -> Result<bool> {
    match optional_field(value, key)? {
        None => Ok(default_value),
        Some(field) => field
            .as_bool()
            .ok_or_else(|| BridgeError::new(format!("{key} must be boolean"))),
    }
}

/// 读取字符串参数；空字符串合法，其他类型报错。
pub fn string_argument(value: &Value, key: &str) -> Result<String> {
    match optional_field(value, key)? {
        None => Ok(String::new()),
        Some(field) => field
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| BridgeError::new(format!("{key} must be string"))),
    }
}

// ---- 数值与地址解析 ----

/// 解析十进制整数或 `0x` 十六进制字符串（不允许负号、空格或尾随字符）。
///
/// # Arguments
/// `text` - 待解析文本，例如 `"115200"` 或 `"0x321"`。
///
/// # Errors
/// 格式非法或超出 `u64` 范围时返回 `BridgeError`。
pub fn parse_decimal_or_hex_u64(text: &str) -> Result<u64> {
    if let Some(digits) = text.strip_prefix("0x") {
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(BridgeError::new(
                "Expected decimal or 0x hexadecimal integer",
            ));
        }
        u64::from_str_radix(digits, 16).map_err(|_| BridgeError::new("Unsigned argument overflow"))
    } else {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(BridgeError::new(
                "Expected decimal or 0x hexadecimal integer",
            ));
        }
        text.parse::<u64>()
            .map_err(|_| BridgeError::new("Unsigned argument overflow"))
    }
}

/// 解析 JSON 无符号整数或十六进制字符串，并限制最大值。
///
/// 适用于 CAN ID、RTT 地址和范围长度等外部协议字段。
pub fn unsigned_argument(value: &Value, maximum: u32) -> Result<u32> {
    let parsed = if let Some(unsigned) = value.as_u64() {
        unsigned
    } else if let Some(signed) = value.as_i64() {
        if signed < 0 {
            return Err(BridgeError::new("Unsigned argument cannot be negative"));
        }
        u64::try_from(signed).map_err(|_| BridgeError::new("Unsigned argument overflow"))?
    } else if let Some(text) = value.as_str() {
        parse_decimal_or_hex_u64(text)?
    } else {
        return Err(BridgeError::new("Expected integer or hexadecimal string"));
    };
    if parsed > u64::from(maximum) {
        return Err(BridgeError::new("Unsigned argument exceeds allowed range"));
    }
    u32::try_from(parsed).map_err(|_| BridgeError::new("Unsigned argument overflow"))
}

/// 严格解析 32 位目标十六进制地址，格式必须为 `0x` 加 1..8 位十六进制。
pub fn parse_address(value: &Value) -> Result<u32> {
    let text = value
        .as_str()
        .ok_or_else(|| BridgeError::new("address must be a hexadecimal string"))?;
    let digits = text
        .strip_prefix("0x")
        .ok_or_else(|| BridgeError::new("address must be 0x followed by 1..8 hex digits"))?;
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(BridgeError::new(
            "address must be 0x followed by 1..8 hex digits",
        ));
    }
    u32::from_str_radix(digits, 16)
        .map_err(|_| BridgeError::new("address must be 0x followed by 1..8 hex digits"))
}

/// 从 JSON 字段读取地址，缺省时回退到给定地址文本。
pub fn address_or_default(value: &Value, key: &str, default_text: &str) -> Result<u32> {
    match optional_field(value, key)? {
        Some(field) => parse_address(field),
        None => parse_address(&Value::String(default_text.to_owned())),
    }
}
