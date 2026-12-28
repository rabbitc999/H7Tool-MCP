---
name: h7tool-hardware
description: 通过 H7-TOOL MCP 工具安全地读取调试器状态、目标内存与 SWD/RTT 信息，并执行 UART/CAN/I2C/SPI 总线事务及 function 0x66 数据通道收发。用于 H7-TOOL 硬件调试、目标探测、总线收发与固件 V2.34 能力验证；不用于修改 H7-TOOL 固件本身。
---

# 使用 H7-TOOL MCP 调试硬件

本 Skill 面向通过 MCP（或 DSH 插件）操作 H7-TOOL 的 AI。目标是先只读确认连接与固件状态，再用最小必要的硬件动作完成用户请求，并在结果中如实区分「已实测」「仅 dry-run」「未验证」。

## 先决条件与安全边界

- 调用前确认用户已连接 H7-TOOL（USB HID，VID `0xC251` / PID `0xF00A`，接口 `MI_02`），并关闭官方 H7-TOOL PC 上位机；上位机会占用独占 HID 接口。
- 任何会打开 HID 的调用（除 `bridge_status` 与 `dry_run=true` 外）都可能访问硬件；不要因为「先试试」而批量调用写操作。
- 只使用工具列表暴露的 14 个工具，不要自行拼接 `--lua-file` 或调用未暴露的 Lua API（如 `pg_enter_debug`、`pg_detect_ic`、`qspi_readid`、`i2c_sniff`、`save_param`、`gpio_pwm_out`、`pg_reset_pin`、`esp32_at` 等）。无参调用这些 API 曾导致固件阻塞约 15 分钟。
- 总线/通道工具先传 `dry_run=true` 校验参数与生成脚本/请求帧，确认后再去掉 `dry_run` 真正执行。
- `channel_transact` 的 0x66 协议仅通道 `0x300`（DAP 控制台文本交换）在 APP V2.34 真机验证；其它通道可能有烧录、显示缓存、文件写入等副作用，未经用户明确要求不要尝试。`0x212`/`0x213` 无响应分帧文档，会被拒绝；`0x69` 不暴露。
- `read_memory`、`rtt_read` 会通过 `pg_init`/`pg_read_mem` 访问目标调试接口；无目标时 `pg_read_uid` 可能返回 `re=1` 加固定占位 UID，不能只信 `re`，应结合 `swd_status.dap_connected` 判断。
- 单条 HID 报告内 Lua 脚本最多 1005 字节，超长参数会被拒绝而不是截断；`read_memory` 默认上限 1024 字节。
- 若设备突然全部超时，提示用户重新插拔 USB 或断电重启，不要连续重试。

## 标准工作流

1. **确认桥接配置**：调用 `bridge_status`（只枚举 HID，不打开设备），确认 `adapter` 配置与设备匹配。
2. **确认调试器在线**：调用 `tool_status` 读取 UID、硬件型号、APP/BOOT/EMMC 版本与测量值；这是判断 HID 是否可用的最小实测。
3. **判断目标连接**：需要 SWD/DAP 状态时先调用只读的 `swd_status`；无目标时应返回 `dap_connected=false` 且 `ok=false`，这是预期结果而非工具失败。
4. **只读硬件信息**：`device_info` 可读取 `hard_info`、`tvcc_v`、10 路 `analog` 与 10 路 `adc`；它只读、无副作用。
5. **读取目标**：`read_memory` 读取有界内存；`target_probe` / `target_identity` 读取配置中的 IDCODE、CPUID、UID。更换目标芯片时先提醒用户核对 `config.json` 的目标地址。
6. **总线事务**：`uart_transact` / `can_transact` / `i2c_transact` / `spi_transact` 先用 `dry_run=true` 生成计划并核对通道、波特率、帧 ID、字节数等，再去掉 `dry_run` 执行。CAN 发送计数只是固件 API 调用计数，不代表远端 ACK。
7. **RTT**：`rtt_read` 搜索或使用指定控制块地址并读取一个 up-buffer；`consume=true` 会提交新的读偏移，属于写目标内存，非用户明确要求不要默认消费。
8. **function 0x66 数据通道**：`channel_transact` 先 `dry_run=true` 返回 `channel_class`、`frame_bytes`、`frame_hex`；只有用户明确要求且了解副作用时才实际发送。实际调用后核对 `status`、`field_a_match`、`declared_length` 与 `payload_*`。

## 工具速查

| 工具 | 是否打开 HID | 用途与关键点 |
| --- | --- | --- |
| `bridge_status` | 否 | 枚举 HID 与显示桥接配置 |
| `tool_status` | 是 | 调试器 UID、版本与测量值（function 0x03） |
| `tool_registers` | 是 | 读取 1..60 个保持寄存器，`address` 为 `0x` 十六进制字符串 |
| `read_memory` | 是 | `pg_read_mem` 读目标内存，受 `limits.max_read_memory_bytes` 限制 |
| `target_probe` | 是 | 读取配置中的 IDCODE/CPUID/UID 并推断 `connected` |
| `target_identity` | 是 | 同探测脚本，返回目标身份信息 |
| `device_info` | 是 | V2.34 只读：硬件信息、TVCC、10 路 analog/adc |
| `swd_status` | 是 | V2.34 只读：`swd_CheckDAP` 与 `pg_swd("RDP"/"RAP",0)` |
| `channel_transact` | 是（`dry_run` 除外） | function 0x66 单次通道收发；支持 `dry_run` |
| `uart_transact` | 是（`dry_run` 除外） | UART 通道 1..8 配置、可选发送与限时接收 |
| `can_transact` | 是（`dry_run` 除外） | CAN/CAN-FD 打开并发送 1..100 帧 |
| `i2c_transact` | 是（`dry_run` 除外） | 7 位地址扫描或有界写/读 |
| `spi_transact` | 是（`dry_run` 除外） | 初始化 SPI，CS0/CS1 有界写/读 |
| `rtt_read` | 是 | 查找/使用 SEGGER RTT 控制块并读取一个 up-buffer |

参数类型、范围和跨字段约束以工具 schema 为准；服务端会在打开设备前再次校验。不要凭印象编造字段名。

## 调用示例

仅本地计划（不打开设备）：

```json
{"name":"channel_transact","arguments":{"channel":768,"body_text":"pg_init()","dry_run":true}}
```

```json
{"name":"uart_transact","arguments":{"dry_run":true,"send_text":"Hi"}}
```

只读硬件信息：

```json
{"name":"device_info","arguments":{}}
{"name":"swd_status","arguments":{}}
```

目标读取（地址与长度必须合法，长度受配置上限约束）：

```json
{"name":"read_memory","arguments":{"address":"0xE000ED00","length":4}}
```

## 结果判读

- 工具返回可能是结构化对象或 `{content:[{type:"text",text:"..."}],isError:true}` 形式的错误；错误文本通常包含 `error` 字段。`isError=true` 表示参数/硬件/协议失败，不要当作设备读数。
- `device_info`：`data.ok` 仅在无错误行且 `hard_info`、`tvcc_v`、10 路 `analog`、10 路 `adc` 全部存在时为真。
- `swd_status`：`ok` 要求 DAP 已连接且 `rdp_re`、`rap_re` 均为 1；未接目标时 `dap_code_hex=0xFFFFFFFF`、`re=0` 属正常。
- `channel_transact`：`ok=status==0`；`payload_hex` 才是实际响应负载，ACK-only 通道与部分 `0x300` 响应可能只有 `FF` 状态字节；`field_a_match` 只是提示。
- 总线事务：`result.data.ok` 表示固件接口报告成功，不等于外部设备端到端确认；请检查 `rx_*`、`tx_count`、`errors` 等原始字段。
- `raw` 字段已去除固件 `[WiFi]` 启动噪声行；其它未知文本原样保留。

## 报告习惯

- 明确写出调用了哪些工具、参数是否为 `dry_run`、实际是否打开 HID。
- 引用关键字段（版本、UID、状态码、`ok`、长度、十六进制负载）而不是只说「成功」。
- 涉及真机失败时保留原始错误文本；如果是无目标/未连接，说明这是预期状态。
- 除非用户明确要求，不修改 `config.json`、固件或目标 Flash。
