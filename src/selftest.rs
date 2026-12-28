//! 不接触硬件的内置回归测试（`--self-test`）。
//!
//! 覆盖协议 CRC、跨报告重组、JSON-RPC 分派、内存与诊断解析、四种总线
//! 事务生成，以及注入假传输的 RTT 环形缓冲、分块和消费顺序验证。
//! 所有断言通过返回 `Ok(())`，失败返回 `BridgeError`，不使用 panic。

use crate::advanced::{self, LuaRequest, LuaRunner, MemoryReader};
use crate::error::{BridgeError, Result};
use crate::firmware;
use crate::protocol::{
    append_modbus_crc, build_channel_request, channel_class, contains_diagnostic_marker,
    is_valid_modbus_frame, parse_channel_response, parse_memory_output, stream_frame_length,
    strip_firmware_noise, ChannelClass, ChannelResponse, ChannelStreamDecoder, FrameLength,
    PrintFrameAssembler, MAX_CHANNEL_PAYLOAD, MAX_CHANNEL_REQUEST_BODY,
};
use crate::schemas::tool_definitions;
use crate::server::{dispatch_request, H7ToolMcpServer};
use serde_json::{json, Value};
use std::path::PathBuf;

// ---- 公共断言辅助 ----

fn check(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(BridgeError::new(message))
    }
}

fn rejects<F: FnOnce() -> Result<()>>(operation: F, message: &str) -> Result<()> {
    check(operation().is_err(), message)
}

fn test_server() -> Result<H7ToolMcpServer> {
    H7ToolMcpServer::new(json!({}), PathBuf::new())
}

// ---- 核心协议、服务器与内置工具回归（第 1 组） ----

/// 运行全部纯本地核心与高级回归测试。
pub fn run_self_tests() -> Result<()> {
    // 短诊断标记必须整行匹配，不能出现在其他文本内部。
    check(
        !contains_diagnostic_marker("RB\nTHERE\n", "RE"),
        "Short Lua marker accepted inside another line",
    )?;
    check(
        contains_diagnostic_marker(" RB\r\nRE\n", "RE"),
        "Complete Lua marker was not recognized",
    )?;

    // function 0x61 响应可能跨三份 HID 报告，最后一报告带 FF 填充。
    let mut print_frame = vec![1, 0x61, 0, 0, 0, 0, 0x08, 0x00];
    for value in 0..2048u32 {
        print_frame.push(value as u8);
    }
    append_modbus_crc(&mut print_frame);
    let mut assembler = PrintFrameAssembler::new();
    let mut offset = 0usize;
    while offset < print_frame.len() {
        let count = std::cmp::min(1024, print_frame.len() - offset);
        let mut report = vec![0xFF; 1024];
        let part = print_frame
            .get(offset..offset + count)
            .ok_or_else(|| BridgeError::new("Invalid test slice"))?;
        report
            .get_mut(..count)
            .ok_or_else(|| BridgeError::new("Invalid test report"))?
            .copy_from_slice(part);
        let complete = assembler.append(&report)?;
        if offset + count < print_frame.len() {
            check(
                complete.is_empty() && assembler.pending(),
                "Fragmented print response completed prematurely",
            )?;
        } else {
            check(
                complete == print_frame && !assembler.pending(),
                "Print response reassembly corrupted binary data",
            )?;
        }
        offset += count;
    }
    let mut corrupt_print = print_frame.clone();
    if let Some(byte) = corrupt_print.get_mut(20) {
        *byte ^= 1;
    }
    rejects(
        || {
            assembler.append(&corrupt_print)?;
            Ok(())
        },
        "Corrupt print response accepted",
    )?;
    rejects(
        || {
            assembler.append(&[1, 0x61, 0, 0, 0, 1, 0, 0])?;
            Ok(())
        },
        "32-bit print length was truncated",
    )?;
    // 通道 2/3 可能包含 NUL/FF 状态字节，必须保持原帧供上层过滤。
    let mut status_frame = vec![1, 0x61, 0, 2, 0, 0, 0, 2, 0, 0xFF];
    append_modbus_crc(&mut status_frame);
    check(
        assembler.append(&status_frame)? == status_frame,
        "Print channel identity or payload changed",
    )?;

    test_advanced()?;
    test_firmware()?;

    let mut known = vec![1, 3, 0, 0, 0, 10];
    append_modbus_crc(&mut known);
    check(
        known.get(6) == Some(&0xC5) && known.get(7) == Some(&0xCD),
        "CRC vector failed",
    )?;
    check(
        is_valid_modbus_frame(&known, known.len()),
        "CRC validation failed",
    )?;
    if let Some(byte) = known.get_mut(0) {
        *byte ^= 1;
    }
    check(
        !is_valid_modbus_frame(&known, known.len()),
        "CRC corruption accepted",
    )?;

    let server = test_server()?;
    let initialize = dispatch_request(
        &server,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }),
    )
    .ok_or_else(|| BridgeError::new("Missing initialize response"))?;
    check(
        initialize
            .get("result")
            .and_then(|result| result.get("protocolVersion"))
            == Some(&json!("2025-06-18")),
        "Initialize failed",
    )?;
    check(tool_definitions()?.len() == 14, "Tool list failed")?;
    check(
        dispatch_request(
            &server,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .is_none(),
        "Notification must be silent",
    )?;
    let unknown_method = dispatch_request(
        &server,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "bad" }),
    );
    check(
        unknown_method
            .as_ref()
            .and_then(|response| response.get("error"))
            .and_then(|error| error.get("code"))
            == Some(&json!(-32601)),
        "Unknown method handling failed",
    )?;
    let invalid_address = dispatch_request(
        &server,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "read_memory",
                "arguments": { "address": "0x100000000", "length": 1 }
            }
        }),
    )
    .ok_or_else(|| BridgeError::new("Missing tools/call response"))?;
    check(
        invalid_address
            .get("result")
            .and_then(|result| result.get("isError"))
            == Some(&json!(true)),
        "Invalid address accepted",
    )?;
    // 索引缺失与非法字典键不得引起 panic，只能返回 isError。
    let missing_argument = dispatch_request(
        &server,
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "read_memory", "arguments": { "length": 1 } }
        }),
    );
    check(
        missing_argument
            .as_ref()
            .and_then(|response| response.get("result"))
            .and_then(|result| result.get("isError"))
            == Some(&json!(true)),
        "Missing argument accepted",
    )?;
    let bad_params = dispatch_request(
        &server,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": [] }),
    );
    check(
        bad_params
            .as_ref()
            .and_then(|response| response.get("error"))
            .and_then(|error| error.get("code"))
            == Some(&json!(-32602)),
        "Non-object params accepted",
    )?;

    let memory = parse_memory_output(
        "read=1\ndata[16]=11 12\ndata[0]=01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F 10",
        0,
        18,
    )?;
    check(
        memory.get("data").and_then(|d| d.get("ok")) == Some(&json!(true)),
        "Memory chunk sorting failed",
    )?;
    rejects(
        || {
            parse_memory_output("read=1\ndata[1]=FF", 0, 1)?;
            Ok(())
        },
        "Memory gap accepted",
    )?;
    Ok(())
}

// ---- 高级总线与 RTT 回归（第 2 组） ----

/// 验证高级事务生成、诊断解析与 RTT 边界行为。
fn test_advanced() -> Result<()> {
    let empty = json!({});
    for name in [
        "uart_transact",
        "can_transact",
        "i2c_transact",
        "spi_transact",
    ] {
        let request = advanced::transaction_request(name, &empty, 8000)?;
        check(
            request.script.len() + 19 <= 1024,
            "Default bus request exceeds HID report",
        )?;
        check(
            !request.script.contains("${"),
            "Unresolved template placeholder",
        )?;
    }
    check(
        advanced::decoded_utf8_text(&[0x41, 0xFF, 0x42]) == "A\u{FFFD}B",
        "Invalid UTF-8 byte replacement failed",
    )?;
    check(
        advanced::lua_string_literal(&[0x00, 0x22, 0x5c, 0xff]) == "\"\\000\\\"\\\\\\255\"",
        "Lua byte escaping failed",
    )?;
    rejects(
        || {
            advanced::parse_hex_bytes("0XG1")?;
            Ok(())
        },
        "Invalid hex characters accepted",
    )?;
    rejects(
        || {
            advanced::parse_hex_bytes("123")?;
            Ok(())
        },
        "Odd hex accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "uart_transact",
                &json!({ "send_text": "x", "send_hex": "41" }),
                8000,
            )?;
            Ok(())
        },
        "Conflicting payload accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request("uart_transact", &json!({ "channel": true }), 8000)?;
            Ok(())
        },
        "Boolean integer accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request("can_transact", &json!({ "frame_id": "0x800" }), 8000)?;
            Ok(())
        },
        "Standard CAN ID overflow accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "can_transact",
                &json!({ "data_text": "123456789" }),
                8000,
            )?;
            Ok(())
        },
        "Classic CAN payload overflow accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "can_transact",
                &json!({ "mode": 2, "remote": true }),
                8000,
            )?;
            Ok(())
        },
        "CAN-FD remote frame accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "can_transact",
                &json!({ "count": 100, "interval_ms": 10000 }),
                8000,
            )?;
            Ok(())
        },
        "CAN excessive duration accepted",
    )?;
    let can_request = advanced::transaction_request(
        "can_transact",
        &json!({
            "extended": true, "frame_id": "0x1FFFFFFF", "count": 10, "interval_ms": 1000
        }),
        8000,
    )?;
    check(
        can_request.timeout_ms == 10500,
        "CAN execution budget not extended",
    )?;
    let fd_request = advanced::transaction_request(
        "can_transact",
        &json!({ "mode": 2, "data_text": "123456789" }),
        8000,
    )?;
    check(
        fd_request.script.contains("123456789"),
        "CAN-FD data missing",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "i2c_transact",
                &json!({ "scan": true, "read_length": 1 }),
                8000,
            )?;
            Ok(())
        },
        "Mixed I2C scan accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request("spi_transact", &json!({ "cs": 2 }), 8000)?;
            Ok(())
        },
        "Invalid SPI CS accepted",
    )?;
    rejects(
        || {
            advanced::transaction_request(
                "uart_transact",
                &json!({ "send_hex": "30".repeat(1024) }),
                8000,
            )?;
            Ok(())
        },
        "Oversized rendered script accepted",
    )?;
    let mut template_values = std::collections::BTreeMap::new();
    template_values.insert("value".to_owned(), "${value}".to_owned());
    check(
        advanced::render_template("${value}", &template_values)? == "${value}\n",
        "Template insertion was rescanned",
    )?;

    let uart_request = advanced::transaction_request("uart_transact", &empty, 8000)?;
    let uart = advanced::transaction_result(
        "uart_transact",
        &uart_request,
        "configured=1.0\nrx_len=3.0\nrx_hex=41 0A 00\nrx_text=ignored\n",
    )?;
    check(
        uart.get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("ok"))
            == Some(&json!(true)),
        "UART decimal output parsing failed",
    )?;
    check(
        uart.get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("rx_text"))
            .and_then(Value::as_str)
            == Some("A\n\0"),
        "UART binary text reconstruction failed",
    )?;
    let broken = advanced::transaction_result(
        "uart_transact",
        &uart_request,
        "configured=1\nrx_len=4\nrx_hex=41\n",
    )?;
    check(
        broken
            .get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("ok"))
            == Some(&json!(false)),
        "Truncated UART output accepted",
    )?;
    let bad_ack = advanced::transaction_result(
        "i2c_transact",
        &advanced::transaction_request("i2c_transact", &empty, 8000)?,
        "initialized=1\nack[0]=1\nread_len=0\n",
    )?;
    check(
        bad_ack
            .get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("ok"))
            == Some(&json!(false)),
        "I2C NACK accepted",
    )?;
    let firmware_error = advanced::transaction_result(
        "uart_transact",
        &uart_request,
        "configured=1\nrx_len=0\nparameter error\n",
    )?;
    check(
        firmware_error
            .get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("ok"))
            == Some(&json!(false)),
        "Firmware error ignored",
    )?;

    let plan = advanced::ring_read_plan(8, 3, 6, 8)?;
    check(
        plan.to_json()
            == json!({
                "available": 5, "readLength": 5, "firstLength": 2,
                "secondLength": 3, "newReadOffset": 3
            }),
        "RTT wrap plan incorrect",
    )?;
    check(
        advanced::ring_read_plan(8, 6, 1, 2)?.read_length == 2,
        "RTT maximum bytes ignored",
    )?;
    check(
        advanced::ring_read_plan(8, 1, 1, 4)?.read_length == 0,
        "Empty ring should not read",
    )?;
    rejects(
        || {
            advanced::ring_read_plan(0, 0, 0, 1)?;
            Ok(())
        },
        "Zero RTT ring accepted",
    )?;
    rejects(
        || {
            advanced::ring_read_plan(8, 8, 0, 1)?;
            Ok(())
        },
        "Out-of-range RTT offset accepted",
    )?;
    rejects(
        || {
            advanced::rtt_parameters(
                &json!({ "ranges": [{ "address": "0xFFFFFFF0", "length": 32 }] }),
                &empty,
            )?;
            Ok(())
        },
        "RTT range overflow accepted",
    )?;
    rejects(
        || {
            advanced::rtt_parameters(&json!({ "consume": "false" }), &empty)?;
            Ok(())
        },
        "String RTT boolean accepted",
    )?;
    rejects(
        || {
            advanced::rtt_parameters(&json!({ "address": "0xFFFFFFF0" }), &empty)?;
            Ok(())
        },
        "RTT descriptor overflow accepted",
    )?;

    // 构造假目标，使用 8 字节环并从偏移 6 读取，先取尾部 2 字节，再取头部 3 字节。
    let consume_executed = std::rc::Rc::new(std::cell::Cell::new(false));
    let current_offset = std::rc::Rc::new(std::cell::Cell::new(6u32));
    let memory_calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(u32, i32)>::new()));

    let fake_lua: &LuaRunner<'_> = &|request: &LuaRequest| {
        if request.script_label.contains("consume") {
            consume_executed.set(true);
            current_offset.set(3);
            return Ok(
                "H7TOOL_RTT_CONSUME_BEGIN\nconsume_written=1\nH7TOOL_RTT_CONSUME_END".to_owned(),
            );
        }
        Ok("RB\nfound=1\nmax_up_buffers=1\nmax_down_buffers=0\nbuffer_address=0x20000100\nbuffer_size=8\nwrite_offset=3\nread_offset=6\nRE".to_owned())
    };
    let fake_memory: &MemoryReader<'_> = &|start_address: u32, length: i32| {
        memory_calls.borrow_mut().push((start_address, length));
        if start_address == 0x2000_0028 && length == 4 {
            return Ok(vec![current_offset.get() as u8, 0, 0, 0]);
        }
        let mut bytes = Vec::new();
        for index in 0..length {
            let addr = start_address - 0x2000_0100 + index as u32;
            bytes.push(addr as u8);
        }
        Ok(bytes)
    };
    let args = json!({ "address": "0x20000000" });
    let rtt = advanced::read_rtt(&args, &empty, fake_lua, fake_memory)?;
    check(
        rtt.get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("rtt_hex"))
            == Some(&json!("06 07 00 01 02")),
        "RTT wrapped bytes incorrect",
    )?;
    check(
        !consume_executed.get() && memory_calls.borrow().len() == 2,
        "Non-consuming RTT unexpectedly wrote offset",
    )?;
    let consuming = json!({ "address": "0x20000000", "consume": true });
    let rtt = advanced::read_rtt(&consuming, &empty, fake_lua, fake_memory)?;
    check(
        consume_executed.get()
            && rtt
                .get("result")
                .and_then(|r| r.get("data"))
                .and_then(|d| d.get("consume_written"))
                == Some(&json!(1)),
        "RTT consume not verified",
    )?;
    consume_executed.set(false);
    let truncated_memory: &MemoryReader<'_> = &|_, _| Ok(Vec::new());
    rejects(
        || {
            advanced::read_rtt(&consuming, &empty, fake_lua, truncated_memory)?;
            Ok(())
        },
        "RTT partial read accepted",
    )?;
    check(
        !consume_executed.get(),
        "RTT offset changed after partial read",
    )?;
    let concurrent_memory: &MemoryReader<'_> = &|start_address, length| {
        if start_address == 0x2000_0028 {
            return Ok(vec![7, 0, 0, 0]);
        }
        fake_memory(start_address, length)
    };
    rejects(
        || {
            advanced::read_rtt(&consuming, &empty, fake_lua, concurrent_memory)?;
            Ok(())
        },
        "Concurrent RTT consumer overwritten",
    )?;
    check(!consume_executed.get(), "Concurrent RTT changed offset")?;
    let not_found: &LuaRunner<'_> =
        &|_| Ok("H7TOOL_RTT_SCAN_BEGIN\nfound=0\nH7TOOL_RTT_SCAN_END".to_owned());
    let rtt = advanced::read_rtt(&empty, &empty, not_found, truncated_memory)?;
    let rtt_data = rtt.get("result").and_then(|r| r.get("data"));
    check(
        rtt_data.and_then(|d| d.get("found")) == Some(&json!(0))
            && rtt_data.and_then(|d| d.get("ok")) == Some(&json!(false)),
        "RTT not-found reported success",
    )?;

    // 2048 字节上限必须拆成四次 512 字节读取，不能超过单次内存通道窗口。
    let large_ring: &LuaRunner<'_> = &|_| {
        Ok("RB\nfound=1\nmax_up_buffers=1\nbuffer_address=0x20000100\nbuffer_size=4096\nwrite_offset=3000\nread_offset=0\nRE".to_owned())
    };
    let chunk_count = std::cell::Cell::new(0usize);
    let chunks: &MemoryReader<'_> = &|_, length| {
        check(length <= 512, "RTT chunk exceeds 512 bytes")?;
        chunk_count.set(chunk_count.get() + 1);
        Ok(vec![0x41; length as usize])
    };
    let rtt = advanced::read_rtt(
        &json!({ "address": "0x20000000", "max_bytes": 2048 }),
        &empty,
        large_ring,
        chunks,
    )?;
    check(
        chunk_count.get() == 4
            && rtt
                .get("result")
                .and_then(|r| r.get("data"))
                .and_then(|d| d.get("read_len"))
                == Some(&json!(2048)),
        "RTT chunking failed",
    )?;
    Ok(())
}

// ---- 固件诊断解析与 0x66 通道回归（第 3 组） ----

/// 辅助函数，构造一帧带合法 CRC 的 function 0x66 响应。
fn channel_response_frame(channel: u16, field_a: u32, status: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![1, 0x66, (channel >> 8) as u8, (channel & 0xFF) as u8];
    frame.push((field_a >> 24) as u8);
    frame.push((field_a >> 16) as u8);
    frame.push((field_a >> 8) as u8);
    frame.push((field_a & 0xFF) as u8);
    let length = payload.len() as u32;
    frame.push((length >> 24) as u8);
    frame.push((length >> 16) as u8);
    frame.push((length >> 8) as u8);
    frame.push((length & 0xFF) as u8);
    frame.push(status);
    frame.extend_from_slice(payload);
    append_modbus_crc(&mut frame);
    frame
}

/// 验证固件 V2.34 新协议（function 0x66 通道、流重组）与只读 Lua API 结果解析。
fn test_firmware() -> Result<()> {
    // 新 Lua 探针脚本必须能装入单报告 0x64 帧且含成对标记。
    check(
        firmware::lua_script_fits_report(firmware::DEVICE_INFO_SCRIPT)
            && firmware::lua_script_fits_report(firmware::SWD_STATUS_SCRIPT),
        "Firmware V2.34 Lua probe script exceeds HID payload",
    )?;
    check(
        firmware::DEVICE_INFO_SCRIPT.contains("H7TOOL_DEV_BEGIN")
            && firmware::DEVICE_INFO_SCRIPT.contains("H7TOOL_DEV_END")
            && firmware::SWD_STATUS_SCRIPT.contains("H7TOOL_SWD_BEGIN")
            && firmware::SWD_STATUS_SCRIPT.contains("H7TOOL_SWD_END"),
        "Firmware V2.34 Lua probe markers missing",
    )?;
    check(
        !firmware::DEVICE_INFO_SCRIPT.contains("save_param")
            && !firmware::DEVICE_INFO_SCRIPT.contains("gpio_pwm_out")
            && !firmware::SWD_STATUS_SCRIPT.contains("\"WDP\"")
            && !firmware::SWD_STATUS_SCRIPT.contains("\"WAP\""),
        "Probe scripts must stay read-only",
    )?;

    // 通道分类与请求帧构造。
    check(
        channel_class(0) == ChannelClass::Download
            && channel_class(2) == ChannelClass::Upload
            && channel_class(0x200) == ChannelClass::Control
            && channel_class(0x300) == ChannelClass::DapExchange
            && channel_class(0x9999) == ChannelClass::Unknown,
        "Channel classification incorrect",
    )?;
    let download = build_channel_request(0, 0x1000_0000, 0x400, &[])?;
    check(
        download.len() == 14
            && download.get(..12) == Some(&[1, 0x66, 0, 0, 0x10, 0, 0, 0, 0, 0, 0x04, 0x00][..])
            && is_valid_modbus_frame(&download, download.len()),
        "Download channel request frame incorrect",
    )?;
    let upload = build_channel_request(2, 0x0020_45A4, 4, &[0x11, 0x22, 0x33, 0x44])?;
    check(
        upload.len() == 18
            && upload.get(..16)
                == Some(
                    &[
                        1, 0x66, 0, 2, 0x00, 0x20, 0x45, 0xA4, 0, 0, 0, 4, 0x11, 0x22, 0x33, 0x44,
                    ][..],
                )
            && is_valid_modbus_frame(&upload, upload.len()),
        "Upload channel request frame incorrect",
    )?;
    let reserved = build_channel_request(0x212, 0, 2, &[0xAA, 0xBB])?;
    check(
        reserved.len() == 16
            && reserved.get(..4) == Some(&[1, 0x66, 0x02, 0x12][..])
            && is_valid_modbus_frame(&reserved, reserved.len()),
        "Reserved inline channel request frame incorrect",
    )?;
    rejects(
        || {
            build_channel_request(0x9999, 0, 0, &[])?;
            Ok(())
        },
        "Unknown channel request accepted",
    )?;
    rejects(
        || {
            build_channel_request(0, 0, 4, &[1, 2, 3, 4])?;
            Ok(())
        },
        "Body accepted on download channel",
    )?;
    rejects(
        || {
            build_channel_request(2, 0, 3, &[1, 2, 3, 4])?;
            Ok(())
        },
        "Mismatched inline body length accepted",
    )?;
    rejects(
        || {
            build_channel_request(0, 0, (MAX_CHANNEL_PAYLOAD + 1) as u32, &[])?;
            Ok(())
        },
        "Oversized channel length accepted",
    )?;

    // 响应解析覆盖 D 类带 payload、ACK-only、DAP 通道、CRC 与长度校验。
    let payload = [0xAA, 0xBB, 0xCC];
    let response_frame = channel_response_frame(0, 0x1000_0000, 0, &payload);
    let parsed = parse_channel_response(&response_frame)?;
    check(
        parsed.channel == 0
            && parsed.field_a == 0x1000_0000
            && parsed.declared_length == 3
            && parsed.status == 0
            && parsed.payload == payload,
        "Channel payload response parsed incorrectly",
    )?;
    let mut corrupt = response_frame.clone();
    if let Some(byte) = corrupt.get_mut(5) {
        *byte ^= 1;
    }
    rejects(
        || {
            parse_channel_response(&corrupt)?;
            Ok(())
        },
        "Corrupt channel response CRC accepted",
    )?;
    let mismatched = channel_response_frame(0, 0, 0, &[1, 2]);
    let mut truncated = mismatched.clone();
    truncated.truncate(mismatched.len() - 3);
    rejects(
        || {
            parse_channel_response(&truncated)?;
            Ok(())
        },
        "Truncated channel response accepted",
    )?;
    let ack_frame = channel_response_frame(2, 0, 0, &[]);
    let ack = parse_channel_response(&ack_frame)?;
    check(
        ack_frame.len() == 15 && ack.channel == 2 && ack.payload.is_empty() && ack.status == 0,
        "Channel ACK response parsed incorrectly",
    )?;
    let mut long_ack = ack_frame.clone();
    if let Some(position) = long_ack.len().checked_sub(2) {
        long_ack.insert(position, 0);
    }
    append_modbus_crc(&mut long_ack);
    rejects(
        || {
            parse_channel_response(&long_ack)?;
            Ok(())
        },
        "Oversized ACK frame accepted",
    )?;
    // 0x300 payload 超过固件 0x600 上限必须拒绝。
    let mut dap_header = vec![1, 0x66, 0x03, 0x00, 0, 0, 0, 0, 0, 0, 0x06, 0x01, 0];
    append_modbus_crc(&mut dap_header);
    rejects(
        || {
            parse_channel_response(&dap_header)?;
            Ok(())
        },
        "Oversized DAP payload accepted",
    )?;
    rejects(
        || {
            parse_channel_response(&channel_response_frame(0x212, 0, 0, &[]))?;
            Ok(())
        },
        "Undocumented channel response framing accepted",
    )?;
    rejects(
        || {
            parse_channel_response(&[])?;
            Ok(())
        },
        "Empty channel response accepted",
    )?;

    // 流长度判定与跨报告重组（普通 0x01 与 0xc8 长帧前缀）。
    check(
        stream_frame_length(&[1, 0x64, 0, 0]) == FrameLength::Complete(19)
            && stream_frame_length(&[1, 0x65, 3, 0]) == FrameLength::Complete(9)
            && stream_frame_length(&[1, 0x60]) == FrameLength::Complete(0x13)
            && stream_frame_length(&[1, 0x83, 2]) == FrameLength::Complete(5)
            && stream_frame_length(&[1, 0x66, 0]) == FrameLength::NeedMore
            && stream_frame_length(&[1, 0x03, 0]) == FrameLength::Invalid,
        "Stream frame length rules incorrect",
    )?;
    let mut decoder = ChannelStreamDecoder::new();
    // 2000 字节 payload 的 0x66 响应跨 3 份报告，最后一份带零填充。
    let big_payload: Vec<u8> = (0..2000usize).map(|index| (index * 7) as u8).collect();
    let big_frame = channel_response_frame(1, 0x2000_0000, 0, &big_payload);
    check(
        big_frame.len() == 2015,
        "Unexpected big channel frame length",
    )?;
    let mut offset = 0usize;
    let mut collected: Vec<Vec<u8>> = Vec::new();
    while offset < big_frame.len() {
        let count = std::cmp::min(1024, big_frame.len() - offset);
        let mut report = vec![0u8; 1024];
        let part = big_frame
            .get(offset..offset + count)
            .ok_or_else(|| BridgeError::new("Invalid big channel slice"))?;
        report
            .get_mut(..count)
            .ok_or_else(|| BridgeError::new("Invalid big channel report"))?
            .copy_from_slice(part);
        let frames = decoder.push(&report);
        if offset + count < big_frame.len() {
            check(
                frames.is_empty() && decoder.pending(),
                "Big channel frame completed early",
            )?;
        } else {
            collected.extend(frames);
        }
        offset += count;
    }
    check(
        collected.len() == 1 && collected.first() == Some(&big_frame) && !decoder.pending(),
        "Big channel response reassembly failed",
    )?;
    // 同一报告内一帧 0x66 ACK + 零填充。
    let mut report = vec![0u8; 1024];
    if let Some(target) = report.get_mut(..ack_frame.len()) {
        target.copy_from_slice(&ack_frame);
    }
    check(
        decoder.push(&report) == vec![ack_frame.clone()] && !decoder.pending(),
        "Padded channel report decoding failed",
    )?;
    // 0xc8 前缀（6 字节）+ 内层标准帧，后跟第二条帧与零填充。
    let mut wrapped = vec![0xc8, 1, 2, 3, 4, 5];
    wrapped.extend_from_slice(&ack_frame);
    wrapped.extend_from_slice(&response_frame);
    let frames = decoder.push(&wrapped);
    check(
        frames == vec![ack_frame.clone(), response_frame.clone()],
        "0xc8 long-frame prefix decoding failed",
    )?;
    let frames = decoder.push(&[0x55, 0x66, 0, 0, 0, 0, 0, 0]);
    check(
        frames.is_empty() && !decoder.pending(),
        "Garbage stream prefix was not discarded",
    )?;

    // 固件噪声过滤。
    check(
        strip_firmware_noise(
            "[WiFi] init: power on ESP32\r\nBoard : D428-9\r\n[WiFi] power on failed, retry\r\nAPP  : V2.34\r\n",
        ) == "Board : D428-9\nAPP  : V2.34",
        "Firmware noise filtering failed",
    )?;

    // device_info 结果解析。
    let mut raw = String::from("H7TOOL_DEV_BEGIN\n");
    raw.push_str("hard_info_0=17033.0\nhard_info_1=1.0\nhard_info_2=320.0\nhard_info_3=240.0\nhard_info_4=0.0\n");
    raw.push_str("tvcc=5.0\n");
    for index in 0..10 {
        raw.push_str(&format!("analog_{index}={index}.5\n"));
        raw.push_str(&format!("adc_{index}={index}0.0\n"));
    }
    raw.push_str("lua_stack_top=0.0\nH7TOOL_DEV_END\n");
    let info = firmware::parse_device_info(&raw)?;
    let data = info
        .get("data")
        .ok_or_else(|| BridgeError::new("Missing device data"))?;
    check(
        data.get("ok") == Some(&json!(true))
            && data.get("tvcc_v") == Some(&json!(5))
            && data.get("analog").and_then(Value::as_array).map(Vec::len) == Some(10)
            && data.get("adc").and_then(Value::as_array).map(Vec::len) == Some(10)
            && data
                .get("hard_info")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                == Some(&json!(17033)),
        "device_info parsing failed",
    )?;
    let partial = firmware::parse_device_info("H7TOOL_DEV_BEGIN\ntvcc=5.0\nH7TOOL_DEV_END\n")?;
    check(
        partial.get("data").and_then(|d| d.get("ok")) == Some(&json!(false)),
        "Incomplete device_info reported success",
    )?;
    let failed = firmware::parse_device_info(
        "H7TOOL_DEV_BEGIN\ntvcc=5.0\nparameter error\nH7TOOL_DEV_END\n",
    )?;
    check(
        failed.get("data").and_then(|d| d.get("errors")).is_some()
            && failed.get("data").and_then(|d| d.get("ok")) == Some(&json!(false)),
        "device_info error line ignored",
    )?;

    // swd_status 结果解析。
    let swd_idle = firmware::parse_swd_status(
        "H7TOOL_SWD_BEGIN\ndap_0=4294967295.0\ndap_1=0.0\ndap_2=0.0\ndap_3=0.0\n\
         rdp_value=1087373312.0\nrdp_re=0.0\nrap_value=16592.0\nrap_re=0.0\nH7TOOL_SWD_END\n",
    )?;
    let idle_data = swd_idle
        .get("data")
        .ok_or_else(|| BridgeError::new("Missing swd data"))?;
    check(
        idle_data.get("dap_connected") == Some(&json!(false))
            && idle_data.get("ok") == Some(&json!(false))
            && idle_data.get("dap_code_hex").and_then(Value::as_str) == Some("0xFFFFFFFF")
            && idle_data.get("rdp_value_hex").and_then(Value::as_str) == Some("0x40D00000")
            && idle_data.get("rap_value_hex").and_then(Value::as_str) == Some("0x000040D0"),
        "Idle swd_status parsing failed",
    )?;
    let swd_live = firmware::parse_swd_status(
        "H7TOOL_SWD_BEGIN\ndap_0=305419896.0\ndap_1=0.0\ndap_2=0.0\ndap_3=0.0\n\
         rdp_value=4660.0\nrdp_re=1.0\nrap_value=0.0\nrap_re=1.0\nH7TOOL_SWD_END\n",
    )?;
    let live_data = swd_live
        .get("data")
        .ok_or_else(|| BridgeError::new("Missing swd data"))?;
    check(
        live_data.get("dap_connected") == Some(&json!(true))
            && live_data.get("ok") == Some(&json!(true))
            && live_data.get("dap_code_hex").and_then(Value::as_str) == Some("0x12345678"),
        "Connected swd_status parsing failed",
    )?;
    let swd_error = firmware::parse_swd_status(
        "H7TOOL_SWD_BEGIN\ndap_0=305419896.0\nrdp_re=1.0\nrap_re=1.0\n\
         pg_swd(\"ZZZ\") Function missing argument\nH7TOOL_SWD_END\n",
    )?;
    check(
        swd_error.get("data").and_then(|d| d.get("ok")) == Some(&json!(false))
            && swd_error
                .get("data")
                .and_then(|d| d.get("errors"))
                .is_some(),
        "pg_swd firmware error line ignored",
    )?;

    // channel_transact 参数校验与帧生成。
    let plan = firmware::channel_plan(
        &json!({ "channel": 0, "length": 1024, "field_a": "0x10000000" }),
        8000,
    )?;
    check(
        plan.frame.len() == 14
            && plan.length == 1024
            && plan.class == ChannelClass::Download
            && !plan.dry_run,
        "Channel download plan incorrect",
    )?;
    let upload_plan =
        firmware::channel_plan(&json!({ "channel": 2, "body_hex": "41 42 43" }), 8000)?;
    check(
        upload_plan.frame.len() == 17 && upload_plan.length == 3 && upload_plan.body_len == 3,
        "Channel upload plan incorrect",
    )?;
    let dap_plan = firmware::channel_plan(
        &json!({ "channel": 0x300, "body_text": "pg_init()", "timeout_ms": 1500 }),
        8000,
    )?;
    check(
        dap_plan.frame.len() == 23 && dap_plan.timeout_ms == 1500,
        "Channel DAP plan incorrect",
    )?;
    let dry_plan = firmware::channel_plan(
        &json!({ "channel": 0x200, "length": 4, "dry_run": true }),
        8000,
    )?;
    check(
        dry_plan.dry_run
            && dry_plan.length == 4
            && dry_plan.frame.len() == 14
            && dry_plan
                .dry_run_json()
                .get("frame_hex")
                .and_then(Value::as_str)
                .map(|text| text.starts_with("01 66 02 00 00 00 00 00 00 00 00 04"))
                .unwrap_or(false),
        "Channel dry-run plan incorrect",
    )?;
    for (arguments, label) in [
        (
            json!({ "channel": 0x9999 }),
            "Unknown channel plan accepted",
        ),
        (
            json!({ "channel": 0x212 }),
            "Undocumented channel response accepted",
        ),
        (
            json!({ "channel": 0, "body_hex": "AA" }),
            "Body on download channel accepted",
        ),
        (
            json!({ "channel": 2, "length": 5, "body_hex": "AA" }),
            "Upload length mismatch accepted",
        ),
        (
            json!({ "channel": 2, "body_text": "A", "body_hex": "41" }),
            "Conflicting channel body accepted",
        ),
        (json!({ "channel": true }), "Boolean channel accepted"),
        (
            json!({ "channel": 0, "field_a": "0x100000000" }),
            "Channel field_a overflow accepted",
        ),
        (
            json!({ "channel": 0, "timeout_ms": 50 }),
            "Channel timeout below minimum accepted",
        ),
    ] {
        rejects(
            || {
                firmware::channel_plan(&arguments, 8000)?;
                Ok(())
            },
            label,
        )?;
    }
    rejects(
        || {
            firmware::channel_plan(
                &json!({ "channel": 0x300, "body_hex": "41".repeat(513) }),
                8000,
            )?;
            Ok(())
        },
        "Oversized DAP body accepted",
    )?;
    let too_big = MAX_CHANNEL_REQUEST_BODY + 1;
    rejects(
        || {
            firmware::channel_plan(
                &json!({ "channel": 2, "body_hex": "41".repeat(too_big) }),
                8000,
            )?;
            Ok(())
        },
        "Oversized inline body accepted",
    )?;

    // 结果封装与 MCP 分派（dry_run 绝不能打开设备）。
    let ack_response = ChannelResponse {
        channel: 2,
        field_a: 0,
        declared_length: 3,
        status: 0,
        payload: Vec::new(),
    };
    let result = firmware::channel_result(&upload_plan, &ack_response);
    check(
        result.get("ok") == Some(&json!(true))
            && result.get("transport").and_then(Value::as_str)
                == Some("h7tool_hid/function_66_channel")
            && result.get("response").and_then(|r| r.get("field_a_match")) == Some(&json!(true)),
        "Channel result wrapper incorrect",
    )?;
    let server = test_server()?;
    let dry = server.call_tool(
        "channel_transact",
        &json!({ "channel": 0, "length": 64, "dry_run": true }),
    )?;
    check(
        dry.get("dry_run") == Some(&json!(true))
            && dry.get("frame_bytes") == Some(&json!(14))
            && dry.get("channel_class").and_then(Value::as_str) == Some("download"),
        "channel_transact dry_run dispatch failed",
    )?;
    check(
        server
            .call_tool("channel_transact", &json!({ "channel": 0x9999 }))
            .is_err(),
        "channel_transact accepted unknown channel",
    )?;
    check(
        server
            .call_tool("device_info", &json!({ "unexpected": 1 }))
            .is_err(),
        "device_info accepted unknown argument",
    )?;
    Ok(())
}
