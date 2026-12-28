"""H7-TOOL MCP 协议回归验证脚本。

本脚本不打开真实 HID 设备，只通过 stdin/stdout 与 ``h7tool_mcp.exe`` 的
MCP stdio 服务交互，覆盖以下验证项。

1. 逐行 JSON、``Content-Length`` 帧、UTF-8、通知与 JSON-RPC 错误码；
2. 14 个工具 schema、非法参数在执行前被拒绝；
3. 四个总线工具的 ``dry_run`` 计划与 ``channel_transact`` 的 0x66 请求帧；
4. 可选的参考对照，与旧版 Python 参考实现生成的 Lua 脚本逐行比较（需显式传入
   ``--reference``，默认跳过）。

运行示例。

    python verify_protocol.py --executable target/release/h7tool_mcp.exe
"""

import argparse
import importlib.util
import json
import re
import subprocess
import sys
from pathlib import Path

# ---- 路径与命令行参数 ----

ROOT = Path(__file__).resolve().parent
# 默认使用 cargo build --release 的产物；其他构建目录请显式传入 --executable。
DEFAULT_EXECUTABLE = ROOT / "target" / "release" / "h7tool_mcp.exe"


def parse_args():
    """解析命令行参数并返回命名空间。

    ``--executable`` 指定待验证的 ``h7tool_mcp`` 可执行文件；``--reference``
    指定旧 Python 参考实现文件，仅在显式提供时执行对照分支。
    """
    parser = argparse.ArgumentParser(description="Verify the H7-TOOL MCP stdio protocol")
    parser.add_argument("--executable", type=Path, default=DEFAULT_EXECUTABLE)
    parser.add_argument("--reference", type=Path)
    return parser.parse_args()


# ---- 子进程与工具调用辅助 ----


def run(executable, payload):
    """把原始字节负载写入 MCP 服务 stdin 并返回 stdout 字节。

    ``payload`` 可以是逐行 JSON，也可以是带 ``Content-Length`` 头的帧；服务
    必须以状态码 0 退出且 stderr 为空（正常协议输出不得污染 stderr）。
    """
    command = [str(executable), "--config", str(ROOT / "config.json")]
    process = subprocess.run(command, input=payload, capture_output=True, timeout=20)
    assert process.returncode == 0, process.stderr.decode(errors="replace")
    assert process.stderr == b"", process.stderr
    return process.stdout


def call_tool(executable, name, arguments):
    """调用一个 MCP 工具并返回 ``(原始 result 对象, 解析后的 JSON 负载)``。

    ``result`` 保留 ``isError`` 以便调用方断言失败路径；成功结果的
    ``content[0].text`` 必须是 JSON，失败结果的 text 中应含 ``error`` 字段。
    """
    request = {
        "jsonrpc": "2.0",
        "id": 101,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }
    response = json.loads(run(executable, json.dumps(request).encode() + b"\n"))["result"]
    return response, json.loads(response["content"][0]["text"])


def crc16(data):
    """计算 Modbus RTU CRC-16/IBM（初值 0xFFFF、多项式 0xA001）。"""
    crc = 0xFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0xA001 if crc & 1 else crc >> 1
    return crc


def normalize(script):
    """压缩 Lua 脚本空白并统一 0x 十六进制大小写，便于参考对照。

    去掉空行与每行首尾空白，并把 ``0x0000abcd`` 规范成 ``0xABCD``。
    """
    script = "\n".join(line.strip() for line in script.splitlines() if line.strip())
    return re.sub(r"0x0*([0-9A-Fa-f]+)", lambda match: "0x" + match[1].upper(), script)


# ---- 第 1 段 基础协议、通知、错误处理与范围限制 ----


def verify_protocol_basics(executable):
    """验证逐行 JSON、通知、非法请求与 ``Content-Length`` 帧，返回工具列表响应。

    返回 ``initialize`` 与 ``tools/list`` 等请求的响应列表，供后续阶段复用
    ``tools/list`` 结果；所有非法参数用例均以 ``isError=true`` 且 payload 带
    ``error`` 字段为通过条件，不访问真实设备。
    """
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 3, "method": "ping"},
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "read_memory", "arguments": {"address": "0x100000000", "length": 4}},
        },
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "tool_registers", "arguments": {"address": "0x0000", "count": True}},
        },
        {
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "target_probe", "arguments": {"unexpected": 1}},
        },
        {
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "read_memory", "arguments": {"address": "0xFFFFFFFF", "length": 4}},
        },
        {
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {"name": "read_memory", "arguments": {}},
        },
    ]
    raw = b"".join(json.dumps(request).encode() + b"\n" for request in requests)
    responses = [json.loads(line) for line in run(executable, raw).splitlines()]

    # 8 个带 id 的请求各产生一条响应；通知不产生响应。
    assert len(responses) == 8
    assert responses[0]["result"]["protocolVersion"] == "2025-06-18"
    assert len(responses[1]["result"]["tools"]) == 14
    assert responses[2]["result"] == {}
    # 非法参数必须在打开设备前被拒绝，并以 MCP isError + JSON error 返回。
    assert all(response["result"]["isError"] for response in responses[3:])
    assert all(
        "error" in json.loads(response["result"]["content"][0]["text"])
        for response in responses[3:]
    )

    # 非法 JSON 与非法 JSON-RPC 载荷分别对应 -32700 与 -32600。
    assert json.loads(run(executable, b"{invalid\n"))["error"]["code"] == -32700
    assert json.loads(run(executable, b"[]\n"))["error"]["code"] == -32600

    # Content-Length 帧必须按字节长度读取 UTF-8 内容并回显中文 id。
    body = json.dumps(
        {"jsonrpc": "2.0", "id": "中文帧", "method": "ping"}, ensure_ascii=False
    ).encode()
    framed = run(executable, b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    header, content = framed.split(b"\r\n\r\n", 1)
    assert len(content) == int(header.split(b":")[1])
    assert json.loads(content)["id"] == "中文帧"
    print("PASS: MCP JSON lines, framing, UTF-8, notifications, invalid inputs and range limits")
    return responses


# ---- 第 2 段 14 个工具 schema 与高级参数校验 ----


def verify_schemas_and_dry_run(executable, responses):
    """检查 14 个工具 schema、四个总线 ``dry_run`` 计划与非法参数拒绝。

    所有调用均不打开真实设备，``dry_run=true`` 只返回 Lua 计划；非法参数
    应在执行前返回 ``isError=true``。
    """
    registered = {tool["name"]: tool for tool in responses[1]["result"]["tools"]}
    # 高级总线/RTT 工具与 V2.34 新增工具必须全部注册。
    assert {"uart_transact", "can_transact", "i2c_transact", "spi_transact", "rtt_read"} <= registered.keys()
    assert {"device_info", "swd_status", "channel_transact"} <= registered.keys()
    # 无参数探针工具不应声明额外参数，避免客户端误传未知字段。
    assert registered["device_info"]["inputSchema"]["properties"] == {}
    assert registered["swd_status"]["inputSchema"]["properties"] == {}

    # 四个总线工具的 dry_run 只生成脚本，检查脚本字节数、单报告上限与模板占位符。
    for tool_name in ("uart_transact", "can_transact", "i2c_transact", "spi_transact"):
        response, plan = call_tool(executable, tool_name, {"dry_run": True})
        assert not response["isError"], plan
        assert plan["dry_run"] and plan["script_bytes"] == len(plan["script"].encode())
        assert plan["script_bytes"] + 19 <= 1024
        assert "${" not in plan["script"]

    # 非法参数表覆盖类型错误、未知字段、范围越界、互斥参数与 DAP body 上限。
    invalid_arguments = [
        ("uart_transact", {"dry_run": True, "channel": 9}),
        ("uart_transact", {"dry_run": True, "send_hex": "GG"}),
        ("uart_transact", {"dry_run": True, "dry_run_bad": True}),
        ("can_transact", {"dry_run": True, "frame_id": "0x800"}),
        ("can_transact", {"dry_run": True, "extended": "false"}),
        ("can_transact", {"dry_run": True, "data_text": "123456789"}),
        ("i2c_transact", {"dry_run": True, "address": "0x80"}),
        ("i2c_transact", {"dry_run": True, "scan": True, "write_hex": "AA"}),
        ("spi_transact", {"dry_run": True, "phase": 2}),
        ("spi_transact", {"dry_run": True, "read_length": 257}),
        ("rtt_read", {"address": "0xFFFFFFF0"}),
        ("rtt_read", {"consume": "false"}),
        ("rtt_read", {"ranges": [{"address": "0xFFFFFFF0", "length": 64}]}),
        ("channel_transact", {}),
        ("channel_transact", {"channel": 0x9999}),
        ("channel_transact", {"channel": 0x212}),
        ("channel_transact", {"channel": 0, "body_hex": "AA"}),
        ("channel_transact", {"channel": 2, "length": 5, "body_hex": "AA"}),
        ("channel_transact", {"channel": 2, "body_text": "A", "body_hex": "41"}),
        ("channel_transact", {"channel": 0, "field_a": "0x100000000"}),
        ("channel_transact", {"channel": 0, "timeout_ms": 50}),
        ("channel_transact", {"channel": 0x300, "body_hex": "41" * 513}),
        ("device_info", {"unexpected": 1}),
        ("swd_status", {"unexpected": 1}),
    ]
    for name, arguments in invalid_arguments:
        response, data = call_tool(executable, name, arguments)
        assert response["isError"] and "error" in data, (name, arguments, data)


# ---- 第 3 段 function 0x66 请求帧与 CRC 校验 ----


def verify_channel_frames(executable):
    """核对 ``channel_transact`` 的 dry-run 帧头、body 与 CRC16。

    覆盖 Download 通道无 body 帧、Upload 通道带 body 帧、DAP 通道文本 body
    与 Control 通道声明长度四种路径；全部为本地编码验证，不打开 HID。
    """
    # Download 通道生成 14 字节纯头帧，fieldA/length 为大端，CRC 为低字节在前。
    response, plan = call_tool(
        executable,
        "channel_transact",
        {"channel": 0, "length": 1024, "field_a": "0x10000000", "dry_run": True},
    )
    assert not response["isError"], plan
    frame = bytes.fromhex(plan["frame_hex"])
    assert plan["dry_run"] and plan["channel"] == "0x0000" and plan["channel_class"] == "download"
    assert plan["frame_bytes"] == 14 and len(frame) == 14
    assert frame[:12] == bytes.fromhex("01 66 00 00 10 00 00 00 00 00 04 00")
    assert frame[12:] == crc16(frame[:12]).to_bytes(2, "little")

    # Upload 通道的 body 为 "ABC"，length 必须等于 body 字节数。
    response, plan = call_tool(
        executable, "channel_transact", {"channel": 2, "body_hex": "41 42 43", "dry_run": True}
    )
    assert not response["isError"] and plan["length"] == 3 and plan["body_bytes"] == 3, plan
    frame = bytes.fromhex(plan["frame_hex"])
    assert len(frame) == 17 and frame[:12] == bytes.fromhex("01 66 00 02 00 00 00 00 00 00 00 03")
    assert frame[12:15] == b"ABC" and frame[15:] == crc16(frame[:15]).to_bytes(2, "little")

    # DAP 0x300 的文本 body "pg_init()" 为 9 字节，帧长 14 + 9 = 23，timeout 透传。
    response, plan = call_tool(
        executable,
        "channel_transact",
        {"channel": 0x300, "body_text": "pg_init()", "timeout_ms": 1500, "dry_run": True},
    )
    assert not response["isError"] and plan["frame_bytes"] == 23 and plan["timeout_ms"] == 1500, plan

    # Control 0x200 无 body，length 仅声明期望读取长度。
    response, plan = call_tool(
        executable, "channel_transact", {"channel": 0x200, "length": 4, "dry_run": True}
    )
    assert not response["isError"] and plan["channel_class"] == "control" and plan["frame_bytes"] == 14, plan
    print("PASS: 14 tool schemas, four dry-run plans, 0x66 dry-run frames and advanced argument validation")


# ---- 第 4 段 可选的新旧 Lua 脚本对照 ----


def verify_reference(executable, reference_path):
    """加载旧 Python 参考实现并比对其生成 Lua 与 MCP dry-run 脚本。

    仅在显式传入 ``--reference`` 时执行；通过替换适配器的 ``_run_lua_script``
    捕获参考脚本，不打开设备。对空白和十六进制大小写做规范化后再比较。
    """
    spec = importlib.util.spec_from_file_location("h7tool_reference", reference_path)
    reference = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = reference
    spec.loader.exec_module(reference)
    adapter = reference.H7ToolHidModbusAdapter({})
    captured = {}

    def capture(script, label, begin_marker, end_marker):
        """替换参考适配器的 Lua 执行入口，仅记录脚本并返回空诊断。"""
        captured["script"] = script.decode("ascii")
        return {"result": {"raw": ""}}

    adapter._run_lua_script = capture

    # 每条用例给出工具名、dry-run 参数与参考实现的脚本生成调用。
    comparisons = [
        (
            "uart_transact",
            {"send_text": "Hi"},
            lambda: adapter.run_uart_transact_script(1, 115200, 0, 8, 1, b"Hi", 256, 500),
        ),
        (
            "can_transact",
            {"data_hex": "01 02"},
            lambda: adapter.run_can_transact_script(
                0, 8, 500000, 500000, 0x321, 0, 0, b"\x01\x02", 1, 0
            ),
        ),
        (
            "i2c_transact",
            {"write_hex": "01", "read_length": 2},
            lambda: adapter.run_i2c_transact_script(100000, False, 0x50, b"\x01", 2),
        ),
        (
            "i2c_transact",
            {"scan": True},
            lambda: adapter.run_i2c_transact_script(100000, True, 0x50, b"", 0),
        ),
        (
            "spi_transact",
            {"write_hex": "9F", "read_length": 3},
            lambda: adapter.run_spi_transact_script(0, 0, 0, 0, b"\x9F", 3, 0),
        ),
    ]
    for name, arguments, generate_reference in comparisons:
        generate_reference()
        _, plan = call_tool(executable, name, dict(arguments, dry_run=True))
        assert normalize(plan["script"]) == normalize(captured["script"]), name
    print("PASS: UART, CAN, I2C scan/transaction and SPI Lua match the Python reference")


def main():
    """按顺序执行各验证阶段；``--reference`` 缺省时在基础验证后提前结束。"""
    args = parse_args()

    # 第 1 阶段 基础协议与工具列表。
    responses = verify_protocol_basics(args.executable)

    # 第 2、3 阶段 schema、非法参数、dry-run 与 0x66 请求帧。
    verify_schemas_and_dry_run(args.executable, responses)
    verify_channel_frames(args.executable)

    # 第 4 阶段 原 Python 对照仅在显式提供参考源文件时执行，独立交付不依赖旧实现。
    if args.reference is not None:
        verify_reference(args.executable, args.reference)


if __name__ == "__main__":
    main()
