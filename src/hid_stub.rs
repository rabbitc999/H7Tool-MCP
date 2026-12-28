//! 非 Windows 平台的 HID 传输占位实现。
//!
//! 原生 HID 依赖 Windows SetupAPI/hid.dll；在非 Windows 上仍可编译并运行
//! 纯逻辑自测、工具 schema 与 dry_run 路径，但任何需要打开设备的调用都会
//! 返回明确的 `BridgeError`，不会 panic。

use crate::error::{BridgeError, Result};
use crate::protocol::ChannelResponse;
use serde_json::Value;

/// HID 设备信息占位类型，保持与 Windows 实现一致的公开形状。
#[derive(Debug, Clone)]
pub struct HidDeviceInfo {
    /// 设备接口路径（UTF-16）。
    pub path: Vec<u16>,
    /// 设备序列号。
    pub serial: String,
    /// 产品名称。
    pub product: String,
    /// USB 接口号。
    pub interface_number: i32,
    /// 输入报告字节数。
    pub input_report_bytes: u16,
    /// 输出报告字节数。
    pub output_report_bytes: u16,
}

// ---- 设备枚举占位 ----

/// 非 Windows 平台无法枚举 HID 设备。
pub fn enumerate_hid_devices(_config: &Value) -> Result<Vec<HidDeviceInfo>> {
    Err(BridgeError::new(
        "Native H7-TOOL HID transport requires Windows",
    ))
}

/// 非 Windows 平台无法枚举 HID 设备。
pub fn hid_device_list(_config: &Value) -> Result<Value> {
    Err(BridgeError::new(
        "Native H7-TOOL HID transport requires Windows",
    ))
}

// ---- 传输会话占位（所有方法恒返回平台不支持错误） ----

/// 非 Windows 平台的传输会话占位；构造即返回错误。
pub struct HidTransport;

impl HidTransport {
    /// 始终返回平台不支持错误。
    pub fn new(_config: &Value) -> Result<Self> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }

    /// 始终返回平台不支持错误。
    pub fn send_frame(&self, _frame: &[u8]) -> Result<()> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }

    /// 始终返回平台不支持错误。
    pub fn receive_report(&self, _ms: i32) -> Result<Vec<u8>> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }

    /// 始终返回平台不支持错误。
    pub fn read_holding_registers(&self, _addr: i32, _count: i32, _unit: i32) -> Result<Vec<i32>> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }

    /// 始终返回平台不支持错误。
    pub fn run_lua_script(
        &self,
        _script: &str,
        _begin: &str,
        _end_marker: &str,
        _execution_timeout_ms: i32,
    ) -> Result<String> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }

    /// 始终返回平台不支持错误；签名为与 Windows 实现保持一致的毒化占位。
    ///
    /// # Errors
    /// 恒返回 `BridgeError`，说明原生 HID 传输仅在 Windows 可用。
    pub fn channel_transact(&self, _frame: &[u8], _timeout_ms: i32) -> Result<ChannelResponse> {
        Err(BridgeError::new(
            "Native H7-TOOL HID transport requires Windows",
        ))
    }
}

/// 非 Windows 平台的协议辅助占位。
pub fn print_declared_length(_frame: &[u8]) -> Result<u32> {
    Err(BridgeError::new(
        "Native H7-TOOL HID transport requires Windows",
    ))
}
