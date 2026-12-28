//! Windows 原生 USB HID 传输层（SetupAPI + OVERLAPPED）。
//!
//! 设备路径保持 UTF-16 供 `CreateFileW` 使用；枚举只读，不打开通信会话。
//! 通信接口固定为 MI_02，报告长度 1025 字节（含 1 字节 report ID）。
//! 所有 Win32 调用集中在本模块，其余模块不含 `unsafe`。

#![allow(unsafe_code)]

use crate::error::{BridgeError, Result};
use crate::json_util::{bounded_integer, config_string, optional_section};
use crate::protocol::{
    append_be16, append_be32, append_modbus_crc, contains_diagnostic_marker, is_valid_modbus_frame,
    parse_channel_response, read_be16, read_be32, strip_firmware_noise, trim_text, ChannelResponse,
    ChannelStreamDecoder, PrintFrameAssembler, HID_PAYLOAD_SIZE, MAX_DIAGNOSTIC_OUTPUT,
};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FlushQueue, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidD_GetProductString, HidD_GetSerialNumberString, HidP_GetCaps,
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// 将 Win32 UTF-16 缓冲区转换为 UTF-8（在第一个 NUL 处结束）。
fn wide_buffer_to_utf8(wide: &[u16]) -> String {
    let end = wide
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(wide.len());
    match wide.get(..end) {
        Some(slice) => String::from_utf16_lossy(slice),
        None => String::new(),
    }
}

/// 从设备路径中解析 `mi_xx` 接口号；解析失败返回 `None`。
fn interface_number_from_path(path: &str) -> Option<i32> {
    let lower = path.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(relative) = lower.get(cursor..)?.find("mi_") {
        let digits_start = cursor + relative + 3;
        let digits = lower.get(digits_start..)?.get(..2)?;
        if digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return i32::from_str_radix(digits, 16).ok();
        }
        cursor = cursor + relative + 1;
    }
    None
}

/// 唯一拥有 Win32 `HANDLE` 的 RAII 容器；禁止复制，防止重复关闭。
struct WindowsHandle(HANDLE);

impl WindowsHandle {
    /// 句柄是否有效（非 `INVALID_HANDLE_VALUE` 且非空）。
    fn is_valid(&self) -> bool {
        self.0 != INVALID_HANDLE_VALUE && !self.0.is_null()
    }
}

impl Drop for WindowsHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// SetupAPI 设备信息列表的 RAII 释放器，保证所有退出路径均释放资源。
struct DeviceInfoList(HDEVINFO);

impl Drop for DeviceInfoList {
    fn drop(&mut self) {
        if self.0 != -1 {
            unsafe {
                SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
}

/// HID 预解析数据的 RAII 释放器。
struct PreparsedData(isize);

impl Drop for PreparsedData {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                HidD_FreePreparsedData(self.0);
            }
        }
    }
}

/// USB HID 枚举快照，路径保持 UTF-16 以供 `CreateFileW` 使用。
#[derive(Debug, Clone)]
pub struct HidDeviceInfo {
    /// 设备接口路径（UTF-16，含结尾 NUL）。
    pub path: Vec<u16>,
    /// 设备序列号（UTF-8）。
    pub serial: String,
    /// 产品名称（UTF-8）。
    pub product: String,
    /// USB 复合接口号，例如 2 表示 MI_02。
    pub interface_number: i32,
    /// 输入报告字节数（含 report ID）。
    pub input_report_bytes: u16,
    /// 输出报告字节数（含 report ID）。
    pub output_report_bytes: u16,
}

/// 只读枚举指定 VID/PID 的 HID 接口与报告长度。
///
/// # Arguments
/// `config` - 服务配置；`adapter.vendor_id` / `adapter.product_id` 默认为 `C251:F00A`。
///
/// # Errors
/// SetupAPI 枚举失败或配置不合法时返回 `BridgeError`。
pub fn enumerate_hid_devices(config: &Value) -> Result<Vec<HidDeviceInfo>> {
    let adapter = optional_section(config, "adapter")?;
    let vid = bounded_integer(adapter, "vendor_id", 0xC251, 0, 65535)? as u16;
    let pid = bounded_integer(adapter, "product_id", 0xF00A, 0, 65535)? as u16;

    let mut guid = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut guid) };
    let info = unsafe {
        SetupDiGetClassDevsW(
            &guid,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if info == -1 {
        return Err(BridgeError::new("Cannot enumerate HID devices"));
    }
    let _list = DeviceInfoList(info);
    let mut found = Vec::new();

    // ---- 枚举阶段，逐个设备接口读取路径、VID/PID、序列号与报告长度 ----
    for index in 0u32.. {
        let mut interface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        let ok =
            unsafe { SetupDiEnumDeviceInterfaces(info, null(), &guid, index, &mut interface_data) };
        if ok == 0 {
            if unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS {
                break;
            }
            return Err(BridgeError::new("HID enumeration failed"));
        }

        // 第一次调用仅获取所需缓冲区大小；按 u32 分配以保证结构体对齐。
        let mut needed = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info,
                &interface_data,
                null_mut(),
                0,
                &mut needed,
                null_mut(),
            );
        }
        if (needed as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            continue;
        }
        let words = (needed as usize).div_ceil(size_of::<u32>());
        let mut buffer = vec![0u32; words];
        let detail_ptr = buffer
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail_ptr).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                info,
                &interface_data,
                detail_ptr,
                needed,
                null_mut(),
                null_mut(),
            ) == 0
            {
                continue;
            }
        }

        // 读取 SP_DEVICE_INTERFACE_DETAIL_DATA_W.DevicePath 的 UTF-16 字符。
        let mut path: Vec<u16> = Vec::new();
        let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let max_units = ((needed as usize).saturating_sub(offset)) / size_of::<u16>();
        let path_ptr = unsafe { std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>() };
        for position in 0..max_units {
            let unit = unsafe { *path_ptr.add(position) };
            if unit == 0 {
                break;
            }
            path.push(unit);
        }
        path.push(0);

        let handle = WindowsHandle(unsafe {
            CreateFileW(
                path.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        });
        if !handle.is_valid() {
            continue;
        }

        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            VendorID: 0,
            ProductID: 0,
            VersionNumber: 0,
        };
        if !unsafe { HidD_GetAttributes(handle.0, &mut attributes) }
            || attributes.VendorID != vid
            || attributes.ProductID != pid
        {
            continue;
        }

        let mut device = HidDeviceInfo {
            path,
            serial: String::new(),
            product: String::new(),
            interface_number: -1,
            input_report_bytes: 0,
            output_report_bytes: 0,
        };
        let path_utf8 = wide_buffer_to_utf8(&device.path);
        device.interface_number = interface_number_from_path(&path_utf8).unwrap_or(-1);

        let mut text = [0u16; 256];
        if unsafe {
            HidD_GetSerialNumberString(
                handle.0,
                text.as_mut_ptr().cast::<c_void>(),
                size_of::<[u16; 256]>() as u32,
            )
        } {
            device.serial = wide_buffer_to_utf8(&text);
        }
        text.fill(0);
        if unsafe {
            HidD_GetProductString(
                handle.0,
                text.as_mut_ptr().cast::<c_void>(),
                size_of::<[u16; 256]>() as u32,
            )
        } {
            device.product = wide_buffer_to_utf8(&text);
        }

        let mut preparsed = 0isize;
        if unsafe { HidD_GetPreparsedData(handle.0, &mut preparsed) } {
            let _preparsed = PreparsedData(preparsed);
            let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
            if unsafe { HidP_GetCaps(preparsed, &mut caps) } == HIDP_STATUS_SUCCESS {
                device.input_report_bytes = caps.InputReportByteLength;
                device.output_report_bytes = caps.OutputReportByteLength;
            }
        }
        found.push(device);
    }
    Ok(found)
}

/// 将原生设备信息转换为 MCP/CLI 的 JSON 列表。
///
/// # Arguments
/// `config` - 服务配置，透传给 [`enumerate_hid_devices`] 以筛选 VID/PID。
///
/// # Errors
/// 枚举失败时返回 `BridgeError`。
pub fn hid_device_list(config: &Value) -> Result<Value> {
    let mut list = Vec::new();
    for device in enumerate_hid_devices(config)? {
        list.push(json!({
            "path": wide_buffer_to_utf8(&device.path),
            "serial_number": device.serial,
            "product": device.product,
            "interface_number": device.interface_number,
            "input_report_bytes": device.input_report_bytes,
            "output_report_bytes": device.output_report_bytes,
        }));
    }
    Ok(Value::Array(list))
}

/// H7-TOOL MI_02 同步传输会话；以原生 OVERLAPPED 实现超时。
pub struct HidTransport {
    handle: WindowsHandle,
    timeout_ms: i32,
}

impl HidTransport {
    /// 选择唯一 MI_02 接口并打开读写会话。
    ///
    /// # Errors
    /// 无设备、多设备、报告长度不符或无法打开时返回 `BridgeError`。
    pub fn new(config: &Value) -> Result<Self> {
        let adapter = optional_section(config, "adapter")?;
        let timeout_ms = bounded_integer(adapter, "timeout_ms", 8000, 100, 60000)?;
        let list = enumerate_hid_devices(config)?;
        let interface_number = bounded_integer(adapter, "interface_number", 2, 0, 255)?;
        let serial = config_string(adapter, "serial_number", "")?;

        let matches: Vec<HidDeviceInfo> = list
            .into_iter()
            .filter(|device| {
                device.interface_number == interface_number
                    && (serial.is_empty() || serial == device.serial)
            })
            .collect();
        if matches.is_empty() {
            return Err(BridgeError::new(concat!(
                "H7-TOOL HID Communication interface not found; connect USB ",
                "and check interface_number"
            )));
        }
        if matches.len() != 1 {
            return Err(BridgeError::new(
                "Multiple H7-TOOL devices: set adapter.serial_number",
            ));
        }
        let selected = match matches.first() {
            Some(device) => device,
            None => {
                return Err(BridgeError::new(
                    "H7-TOOL HID Communication interface not found",
                ))
            }
        };
        if selected.input_report_bytes != 1025 || selected.output_report_bytes != 1025 {
            return Err(BridgeError::new(
                "Unsupported HID report length; expected 1025 bytes including report ID",
            ));
        }
        let handle = WindowsHandle(unsafe {
            CreateFileW(
                selected.path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        });
        if !handle.is_valid() {
            return Err(BridgeError::new(format!(
                "Cannot open H7-TOOL HID; Windows error {}",
                unsafe { GetLastError() }
            )));
        }
        unsafe { HidD_FlushQueue(handle.0) };
        Ok(Self { handle, timeout_ms })
    }

    /// 通过 OVERLAPPED 执行有超时的 HID 读写。
    ///
    /// 流程分三段进行，先异步发起 `ReadFile`/`WriteFile`；若返回
    /// `ERROR_IO_PENDING` 再等待事件并取消超时请求；最后用
    /// `GetOverlappedResult` 收敛实际传输字节数。
    ///
    /// # Arguments
    /// `write` - `true` 写入、`false` 读取。
    /// `buffer` - 写入数据或预分配读取缓冲区（读取时长度必须为 1025）。
    /// `ms` - 最长等待时间（毫秒）。
    ///
    /// # Errors
    /// 写超时、短写或 Win32 I/O 错误时返回 `BridgeError`；读取超时返回空数组。
    fn perform_io(&self, write: bool, mut buffer: Vec<u8>, ms: i32) -> Result<Vec<u8>> {
        let event = WindowsHandle(unsafe { CreateEventW(null(), 1, 0, null()) });
        if !event.is_valid() {
            return Err(BridgeError::new("Cannot create HID event"));
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..OVERLAPPED::default()
        };
        let mut transferred = 0u32;
        let ok = unsafe {
            if write {
                WriteFile(
                    self.handle.0,
                    buffer.as_ptr(),
                    buffer.len() as u32,
                    &mut transferred,
                    &mut overlapped,
                )
            } else {
                ReadFile(
                    self.handle.0,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut transferred,
                    &mut overlapped,
                )
            }
        };
        if ok == 0 {
            if unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(BridgeError::new(format!("HID I/O failed: {}", unsafe {
                    GetLastError()
                })));
            }
            let wait = unsafe { WaitForSingleObject(event.0, ms as u32) };
            if wait != WAIT_OBJECT_0 {
                unsafe {
                    CancelIoEx(self.handle.0, &overlapped);
                    GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, 1);
                }
                if wait == WAIT_TIMEOUT && !write {
                    return Ok(Vec::new());
                }
                return Err(BridgeError::new("HID I/O timeout or wait failure"));
            }
            if unsafe { GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, 0) } == 0
            {
                return Err(BridgeError::new("HID completion failed"));
            }
        }
        if write && transferred as usize != buffer.len() {
            return Err(BridgeError::new("HID short write"));
        }
        let count = std::cmp::min(transferred as usize, buffer.len());
        buffer.truncate(count);
        Ok(buffer)
    }

    /// 把协议帧封装为固定 1025 字节 HID 输出报告。
    ///
    /// 首字节 report ID=0，其余未用字节填零。
    ///
    /// # Arguments
    /// `frame` - 以 Modbus CRC 结尾的协议帧，长度不超过 1024 字节。
    ///
    /// # Errors
    /// 帧超长或底层写失败时返回 `BridgeError`。
    pub fn send_frame(&self, frame: &[u8]) -> Result<()> {
        if frame.len() > HID_PAYLOAD_SIZE {
            return Err(BridgeError::new("Lua/frame exceeds one HID payload"));
        }
        let mut report = vec![0u8; HID_PAYLOAD_SIZE + 1];
        let target = report
            .get_mut(1..1 + frame.len())
            .ok_or_else(|| BridgeError::new("HID report buffer too small"))?;
        target.copy_from_slice(frame);
        self.perform_io(true, report, self.timeout_ms)?;
        Ok(())
    }

    /// 读取报告并剥离 Windows 的 report ID 字节；超时返回空数组。
    ///
    /// # Arguments
    /// `ms` - 等待报告的毫秒数。
    ///
    /// # Errors
    /// report ID 非 0 或底层 HID 读失败时返回 `BridgeError`。
    pub fn receive_report(&self, ms: i32) -> Result<Vec<u8>> {
        let mut report = self.perform_io(false, vec![0u8; HID_PAYLOAD_SIZE + 1], ms)?;
        if !report.is_empty() {
            if report.first() != Some(&0) {
                return Err(BridgeError::new("Unexpected HID report ID"));
            }
            report.drain(..1);
        }
        Ok(report)
    }

    /// 发送 function 03 并等待匹配的寄存器应答。
    ///
    /// 超时前持续读取报告，只接受 unit 与 function 匹配且 CRC 合法的
    /// Modbus 帧；`function == 0x83` 按 Modbus 异常码立即失败。
    ///
    /// # Arguments
    /// `addr` - 16 位起始寄存器地址。
    /// `count` - 1..60 个寄存器，不允许跨越 `0xFFFF`。
    /// `unit` - Modbus unit ID（配置为 0..255）。
    pub fn read_holding_registers(&self, addr: i32, count: i32, unit: i32) -> Result<Vec<i32>> {
        if !(0..=65535).contains(&addr) || !(1..=60).contains(&count) || addr + count > 65536 {
            return Err(BridgeError::new("Register range invalid"));
        }
        let mut request = vec![unit as u8, 3];
        append_be16(&mut request, addr as u32);
        append_be16(&mut request, count as u32);
        append_modbus_crc(&mut request);
        self.send_frame(&request)?;

        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms as u64);
        while Instant::now() < deadline {
            let report = self.receive_report(100)?;
            if report.len() < 5 || report.first() != Some(&(unit as u8)) {
                continue;
            }
            let function = *report
                .get(1)
                .ok_or_else(|| BridgeError::new("Short register response"))?;
            let byte_count = *report
                .get(2)
                .ok_or_else(|| BridgeError::new("Short register response"))?;
            let frame_length = if function == 3 {
                (5 + usize::from(byte_count)).min(report.len())
            } else {
                5
            };
            if !is_valid_modbus_frame(&report, frame_length) {
                continue;
            }
            if function == 0x83 {
                return Err(BridgeError::new(format!("Modbus exception {byte_count}")));
            }
            if function != 3 || byte_count as i32 != count * 2 {
                continue;
            }
            let mut values = Vec::with_capacity(count as usize);
            for index in 0..count {
                let position = 3 + 2 * index as usize;
                let high = *report
                    .get(position)
                    .ok_or_else(|| BridgeError::new("Truncated register response"))?;
                let low = *report
                    .get(position + 1)
                    .ok_or_else(|| BridgeError::new("Truncated register response"))?;
                values.push(i32::from(u16::from_be_bytes([high, low])));
            }
            return Ok(values);
        }
        Err(BridgeError::new(
            "No matching HID register response; close vendor application and retry",
        ))
    }

    /// 上传单报告 Lua 并轮询 Lua 打印通道 0，收集完整诊断输出。
    ///
    /// 只有同时收到 0x64 ACK 与成对输出标记才返回成功；ACK 不等于执行成功。
    /// 通道 2/3 携带二进制状态与 UART 监视数据，绝不进入文本解析。
    ///
    /// 交互分为三阶段，依次为 0x64 上传脚本、每 20 ms 发送 0x61 轮询打印、
    /// 用 [`PrintFrameAssembler`] 重组通道 0 的文本片段并检查起止标记。
    ///
    /// # Arguments
    /// `script` - 完整 Lua 脚本，必须同时包含 `begin` 与 `end_marker`。
    /// `begin` - 输出起始标记，用于校验脚本与输出归属。
    /// `end_marker` - 输出结束标记。
    /// `execution_timeout_ms` - 执行超时；`<= 0` 时退回会话默认超时。
    ///
    /// # Errors
    /// 标记缺失、上传失败、超过 1 MiB 输出、无 ACK 或超时时返回
    /// `BridgeError`。
    pub fn run_lua_script(
        &self,
        script: &str,
        begin: &str,
        end_marker: &str,
        execution_timeout_ms: i32,
    ) -> Result<String> {
        if !script.contains(begin) || !script.contains(end_marker) {
            return Err(BridgeError::new("Lua diagnostic markers missing"));
        }
        unsafe { HidD_FlushQueue(self.handle.0) };

        // ---- 0x64 上传阶段，帧头 16 字节固定为 unit/report/通道/长度/参数/发送长度 ----
        // 随后是脚本字节与结尾 NUL，再追加 Modbus CRC。
        let script_bytes = script.len() + 1;
        let mut request = vec![1, 0x64, 0, 0];
        append_be32(&mut request, script_bytes as u32);
        append_be32(&mut request, 0);
        append_be32(&mut request, script_bytes as u32);
        request.extend_from_slice(script.as_bytes());
        request.push(0);
        append_modbus_crc(&mut request);
        self.send_frame(&request)?;

        let mut ack = false;
        let mut finished = false;
        let mut output = String::new();
        let mut assembler = PrintFrameAssembler::new();
        let budget = if execution_timeout_ms > 0 {
            execution_timeout_ms
        } else {
            self.timeout_ms
        };
        let deadline = Instant::now() + Duration::from_millis(budget as u64);
        let mut next_poll = Instant::now();

        // ---- 轮询阶段，未在重组中时每 20 ms 发送 0x61 拉取打印数据 ----
        while Instant::now() < deadline {
            if !assembler.pending() && Instant::now() >= next_poll {
                let mut poll = vec![1, 0x61, 0, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0];
                append_modbus_crc(&mut poll);
                self.send_frame(&poll)?;
                next_poll = Instant::now() + Duration::from_millis(20);
            }
            let report = self.receive_report(50)?;
            if report.is_empty() {
                continue;
            }
            // ---- 接收阶段，先校验 19 字节 0x64 ACK，再交给 0x61 重组器 ----
            if !assembler.pending()
                && report.len() >= 19
                && report.first() == Some(&1)
                && report.get(1) == Some(&0x64)
                && is_valid_modbus_frame(&report, 19)
                && report.get(2) == Some(&0)
                && report.get(3) == Some(&0)
            {
                ack = true;
            } else {
                let frame = assembler.append(&report)?;
                // 只接收通道 0 的 Lua 文本，其余通道的身份信息保持不变以便过滤。
                if frame.is_empty() || frame.get(2) != Some(&0) || frame.get(3) != Some(&0) {
                    continue;
                }
                let length = match frame.get(6..8).and_then(|s| <[u8; 2]>::try_from(s).ok()) {
                    Some(pair) => usize::from(u16::from_be_bytes(pair)),
                    None => continue,
                };
                let chunk = match frame.get(8..8 + length) {
                    Some(slice) => slice,
                    None => continue,
                };
                output.push_str(&String::from_utf8_lossy(chunk));
                if output.len() > MAX_DIAGNOSTIC_OUTPUT {
                    return Err(BridgeError::new("Diagnostic output exceeds 1 MiB"));
                }
                finished = contains_diagnostic_marker(&output, begin)
                    && contains_diagnostic_marker(&output, end_marker);
            }
            if ack && finished {
                return Ok(trim_text(&strip_firmware_noise(&output)).to_owned());
            }
        }
        if !ack {
            return Err(BridgeError::new(
                "No Lua acknowledgement; close vendor application and retry",
            ));
        }
        Err(BridgeError::new(format!(
            "Lua diagnostic output incomplete: {}",
            strip_firmware_noise(&output)
        )))
    }

    /// 发送一帧 function 0x66 数据通道请求并等待同一通道的响应。
    ///
    /// 响应可跨越多个 HID 报告，也可能带 `0xc8` 长帧前缀或与其他帧粘包；
    /// 非 0x66 帧与其它通道的响应会被忽略直到超时。仅接受单条 HID 报告
    /// 大小（≤1024 字节）的请求帧，不尝试固件未验证的多报告请求分片。
    ///
    /// # Arguments
    /// `frame` - 已构造好的完整 0x66 请求帧（含 CRC），通道号取自其第
    /// 2..4 字节。
    /// `timeout_ms` - 等待响应的毫秒数；`<= 0` 时使用会话默认超时。
    ///
    /// # Errors
    /// 请求帧非法、HID 写失败、CRC/帧长错误或超时未收到匹配通道响应时
    /// 返回 `BridgeError`。
    pub fn channel_transact(&self, frame: &[u8], timeout_ms: i32) -> Result<ChannelResponse> {
        if frame.len() < 4 || frame.first() != Some(&1) || frame.get(1) != Some(&0x66) {
            return Err(BridgeError::new("Not a function 0x66 request frame"));
        }
        if frame.len() > HID_PAYLOAD_SIZE {
            return Err(BridgeError::new(
                "Function 0x66 request exceeds one HID payload",
            ));
        }
        let channel = read_be16(frame, 2)?;
        let budget = if timeout_ms > 0 {
            timeout_ms
        } else {
            self.timeout_ms
        };
        unsafe { HidD_FlushQueue(self.handle.0) };
        self.send_frame(frame)?;

        // ---- 响应阶段，清空队列后发送请求，流式重组并匹配同通道 0x66 响应 ----
        let mut decoder = ChannelStreamDecoder::new();
        let deadline = Instant::now() + Duration::from_millis(budget as u64);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.as_millis().clamp(1, 100) as i32;
            let report = self.receive_report(wait)?;
            if report.is_empty() {
                continue;
            }
            for candidate in decoder.push(&report) {
                if candidate.first() != Some(&1) || candidate.get(1) != Some(&0x66) {
                    continue;
                }
                if read_be16(&candidate, 2)? != channel {
                    continue;
                }
                return parse_channel_response(&candidate);
            }
        }
        Err(BridgeError::new(format!(
            "No function 0x66 response on channel 0x{channel:04X} within {budget} ms"
        )))
    }
}

/// 解析 function 0x61 响应中声明的 32 位大端载荷长度，供协议测试复用。
///
/// # Arguments
/// `frame` - 至少 8 字节的 0x61 响应帧。
///
/// # Errors
/// 帧长度不足 8 字节时返回 `BridgeError`。
pub fn print_declared_length(frame: &[u8]) -> Result<u32> {
    read_be32(frame, 4)
}
