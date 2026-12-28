//! 错误类型定义。
//!
//! 与 C++ 版 `BridgeError` 对齐：所有可预期的参数错误、设备错误、协议错误
//! 都收敛到同一类型，由 MCP 层转换为 `isError=true` 的 text content，
//! 或由 CLI 层转换为 stderr 上的 JSON 并以状态码 2 退出。

use std::fmt;

// ---- 错误主体与 fmt/From 转换 ----

/// 可预期参数或硬件异常；绝不在请求路径上使用 panic。
#[derive(Debug, Clone)]
pub struct BridgeError(pub String);

impl BridgeError {
    /// 以任意可显示文本构造错误。
    ///
    /// # Arguments
    /// `message` - 用户可读的错误说明，允许包含中文与设备输出片段。
    pub fn new<S: Into<String>>(message: S) -> Self {
        Self(message.into())
    }

    /// 返回错误文本切片。
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BridgeError {}

/// 本 crate 中统一使用的结果别名。
pub type Result<T> = std::result::Result<T, BridgeError>;

impl From<serde_json::Error> for BridgeError {
    fn from(err: serde_json::Error) -> Self {
        Self(format!("JSON error: {err}"))
    }
}

impl From<std::io::Error> for BridgeError {
    fn from(err: std::io::Error) -> Self {
        Self(format!("I/O error: {err}"))
    }
}

impl From<regex::Error> for BridgeError {
    fn from(err: regex::Error) -> Self {
        Self(format!("Regex error: {err}"))
    }
}

impl From<std::num::ParseIntError> for BridgeError {
    fn from(err: std::num::ParseIntError) -> Self {
        Self(format!("Integer parse error: {err}"))
    }
}
