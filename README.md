# H7-TOOL MCP

用 Rust 实现的 H7-TOOL MCP（Model Context Protocol）服务：通过 USB HID 将 H7-TOOL 调试器接入 Codex 等 MCP 客户端，提供目标识别、内存读取、UART/CAN/I²C/SPI、SEGGER RTT，以及固件 V2.34 新增的硬件信息/模拟量读取、SWD DAP 只读查询与 function 0x66 数据通道事务。

- 当前版本：**0.3.0**（crate `h7tool-mcp`，二进制 `h7tool_mcp.exe`）
- 参考版本：官方 PC **V2.3.4**、固件 **APP V2.34 / BOOT V2.06 / EMMC V2.33**
- 默认目标配置：**STM32H743**（`config.json`）
- 传输：Windows SetupAPI + HID（VID `0xC251` / PID `0xF00A`，接口 `MI_02`，报告 1025 字节，OVERLAPPED 异步 I/O）
- 协议：JSON-RPC 2.0 over stdio（逐行 JSON 与 `Content-Length` 帧均支持）

## 环境要求

- Windows 10 及以上。
- 构建需要 Rust 稳定工具链（已验证 `rustc`/`cargo` 1.98.1，edition 2021）。
- 使用硬件功能时需要连接 H7-TOOL，并按实际接线连接目标与总线；调用前请关闭官方 H7-TOOL PC 上位机。
- Python 3 仅用于开发期验证脚本 `verify_protocol.py`，不参与服务运行。
- 服务不依赖 Python、Qt 或 C++ 运行库。

## 构建与测试

```powershell
cargo build --release                      # 生成 target\release\h7tool_mcp.exe
cargo test                                 # 集成测试（畸形参数无 panic、JSON-RPC、stdio 帧）
.\target\debug\h7tool_mcp.exe --self-test  # 不接触硬件的内置回归
python .\verify_protocol.py --executable .\target\debug\h7tool_mcp.exe
```

`verify_protocol.py` 不打开真实设备，验证 14 个工具 schema、四种总线 `dry_run` 计划、`channel_transact` 请求帧编码与 CRC、非法参数拒绝、逐行 JSON 与 `Content-Length` 帧。

## 运行与 MCP 客户端配置

```powershell
.\target\release\h7tool_mcp.exe --config .\config.json
```

不指定动作时进入 MCP stdio 服务。**建议始终显式传入 `--config`**：默认查找可执行文件同目录的 `config.json`；显式指定的文件不存在时程序以状态码 2 退出，并在 stderr 输出 JSON 错误。

支持 `mcpServers` 格式的客户端可这样配置（路径替换为实际绝对路径）：

```json
{
  "mcpServers": {
    "h7tool": {
      "command": "D:/Desktop/Workspace/H7Tool-MCP/target/release/h7tool_mcp.exe",
      "args": ["--config", "D:/Desktop/Workspace/H7Tool-MCP/config.json"]
    }
  }
}
```

Codex 命令行注册示例：

```powershell
codex mcp add h7tool -- D:/Desktop/Workspace/H7Tool-MCP/target/release/h7tool_mcp.exe --config D:/Desktop/Workspace/H7Tool-MCP/config.json
```

## AI Skill 与 DSH / MCP 插件

仓库按 Lepus 的插件组织方式提供一份 Skill 和两套插件：

- `skills/h7tool-hardware/SKILL.md`：指导 AI 先只读确认连接、再用最小必要动作操作 H7-TOOL 的 Skill，包含工具速查、`dry_run` 流程、副作用边界与结果判读。Skill 的权威源文件是这一份。
- `plugins/mcp-h7tool/`：标准 MCP stdio 包装器。`server.mjs` 转发 14 个工具到内置的 `h7tool_mcp.exe`，并通过 `resources/list` / `resources/read` 暴露 `h7tool://skill/h7tool-hardware`。详见 [`plugins/mcp-h7tool/README.md`](plugins/mcp-h7tool/README.md)。
- `plugins/dsh-h7tool/`：DeepSeek Harness 插件。内嵌 `h7tool-hardware` Skill 与 14 个 host-plane 工具（经 `h7tool_mcp.exe --call` 转发），自带默认配置，安装后不依赖仓库路径或 `PATH`。详见 [`plugins/dsh-h7tool/README.md`](plugins/dsh-h7tool/README.md)。

打包与验证（两个插件均需先把可执行文件复制到各自的 `bin/`）：

```powershell
cargo build --release
node plugins/mcp-h7tool/scripts/package.mjs
node plugins/dsh-h7tool/scripts/package.mjs
node --test plugins/mcp-h7tool/test/mcp.test.mjs
node --test plugins/dsh-h7tool/test/plugin.test.mjs
```

修改 `skills/h7tool-hardware/SKILL.md` 或 Rust 工具 schema 后，需要重新运行上述 `package.mjs`（或 `scripts/build.mjs`）并提交生成的 Skill/schema 文件。

### 命令行选项

| 选项 | 说明 |
| --- | --- |
| `--config PATH` | 配置文件路径 |
| `--list-hid-devices` | 枚举 VID/PID 匹配的 HID 接口（只读） |
| `--probe-h7tool` | 调用 `tool_status` 读取调试器状态 |
| `--target-probe` | 调用 `target_probe` |
| `--call TOOL --arguments JSON` | 直接调用一个 MCP 工具并输出缩进 JSON |
| `--lua-file PATH` | 本地调试入口：上传 1..1005 字节 Lua 脚本并打印原始诊断输出（不是 MCP 工具） |
| `--self-test` | 运行内置纯本地回归测试 |
| `--help` | 显示用法 |

## 工具列表（14 个）

| 工具 | 传输 / 机制 | 说明 |
| --- | --- | --- |
| `bridge_status` | SetupAPI | 枚举 HID 设备并显示桥接配置；不打开设备 |
| `tool_status` | function 0x03 | 读取 UID、硬件型号、固件版本、GPIO 与 10 路测量值；V2.34 实测通过 |
| `tool_registers` | function 0x03 | 读取 1..60 个保持寄存器（`address` 为 `0x` 十六进制字符串） |
| `read_memory` | 0x64 + 0x61 | 通过 `pg_init`/`pg_read_mem` 读取目标内存；默认上限 1024 字节 |
| `target_probe` | 0x64 + 0x61 | 读取配置指定的 IDCODE、CPUID、UID 并推断 `connected` |
| `target_identity` | 0x64 + 0x61 | 与 `target_probe` 共用探测脚本，返回身份信息 |
| `device_info` | 0x64 + 0x61 | **V2.34 新增**：只读调用 `get_hard_info`/`get_tvcc`/`read_analog(0..9)`/`read_adc(0..9)`/`get_lua_stack_top` |
| `swd_status` | 0x64 + 0x61 | **V2.34 新增**：只读调用 `swd_CheckDAP` 与 `pg_swd("RDP"/"RAP", 0)` |
| `channel_transact` | function 0x66 | **V2.34 新增**：单次数据通道收发；支持 `dry_run` |
| `uart_transact` | 0x64 + 0x61 | 配置 UART（通道 1..8）、可选发送、限时接收；支持 `dry_run` |
| `can_transact` | 0x64 + 0x61 | 打开 CAN/CAN-FD 并发 1..100 帧；支持 `dry_run` |
| `i2c_transact` | 0x64 + 0x61 | 7 位地址扫描或一次有界写/读；支持 `dry_run` |
| `spi_transact` | 0x64 + 0x61 | 初始化 SPI、选择 CS0/CS1 写/读；支持 `dry_run` |
| `rtt_read` | 0x64 + 0x61 | 搜索或指定 SEGGER RTT 控制块并读取一个 up-buffer |

参数类型、取值范围与跨字段约束以 `tools/list` 返回的 schema 为准，服务端在打开设备前会再次校验。总线工具与 `channel_transact` 的 `dry_run=true` 只校验参数并返回 Lua 计划 / 请求帧十六进制，**不会打开 HID**；省略或设为 `false` 时会实际访问设备。

### `channel_transact`（function 0x66）

- 请求帧：`01 66 ch(u16 BE) fieldA(u32 BE) len(u32 BE) [body] CRC16(LE)`，CRC 为 Modbus CRC-16（初值 `0xFFFF`、多项式 `0xA001`，低字节在前）。
- 只有 Upload 类通道（`2`、`3`、`0x212`、`0x213`）与 DAP 通道（`0x300`）携带内联 body，且 `length` 必须等于 body 字节数；Download 类（`0`、`1`、`0x100`–`0x102`、`0x201`、`0x203`、`0x204`、`0x210`、`0x211`）与 Control 类（`0x200`、`0x202`）不允许 body，`length` 仅声明期望读取长度。
- 响应帧：`01 66 ch fieldA len status payload[len] CRC`。ACK-only 通道（`2`、`3`、`0x200`、`0x202`）恒为 15 字节；`0x300` payload 上限 `0x600`，其余通道 `0x3FF0`。
- 接收侧支持跨多份 HID 报告重组、`0xc8` 6 字节长帧前缀与多帧粘包；请求限制在单条 1024 字节 HID 报告内（body ≤ 1010 字节，`0x300` body ≤ 512 字节），不尝试固件未验证的多报告发送分片。
- `field_a` 为 PC 侧主机缓冲区地址 cookie，固件通常原样回显但不会解引用；实测 `0x300` 响应帧的 `fieldA` 为 0。返回结果中的 `field_a_match` 仅提示是否一致。
- **仅通道 `0x300`（DAP 控制台文本交换）已在真机验证**，其余通道语义与副作用未实测，调用前请先 `dry_run`。`0x212`/`0x213` 无响应分帧文档会被拒绝；`0x69` 为内部吞吐压测帧，不暴露。

### `device_info` 与 `swd_status`

- `device_info` 返回 `data.ok`、`hard_info`（5 个数值）、`tvcc_v`、`analog[10]`、`adc[10]`、`analog_names`、`lua_stack_top`。`ok` 仅在无错误行且 10 路模拟量与 10 路 ADC 全部返回时为真。
- `swd_status` 仅执行只读操作；返回 `dap_code_hex`、`dap_connected`（首值非 `0xFFFFFFFF`/0 的启发式判定）、`rdp_value(_hex)`、`rdp_re`、`rap_value(_hex)`、`rap_re`、`ok`。`ok` 要求 DAP 已连接且两个 `re` 均为 1。固件直接打印的 `pg_swd("...") Function missing argument` 行会被识别进 `errors`。
- `device_info`/`swd_status` 的 `raw` 已去除固件启动期 `[WiFi]` 噪声行。

## 配置（`config.json`）

| 配置项 | 当前值 | 含义 |
| --- | --- | --- |
| `adapter.type` | `h7tool_hid` | 适配器类型，仅支持 `h7tool_hid` |
| `adapter.vendor_id` | `49745`（`0xC251`） | USB VID |
| `adapter.product_id` | `61450`（`0xF00A`） | USB PID |
| `adapter.interface_number` | `2` | HID 接口号 |
| `adapter.timeout_ms` | `8000` | 适配器超时（100..60000 ms），也是 Lua 默认执行预算 |
| `adapter.unit_id` | `1` | Modbus 单元 ID（0..255） |
| `limits.max_read_memory_bytes` | `1024` | `read_memory` 单次读取上限 |
| `target.family` | `STM32H743` | 目标系列标记（不参与自动识别） |
| `target.idcode_address` | `0x5C001000` | IDCODE 地址 |
| `target.cpuid_address` | `0xE000ED00` | CPUID 地址 |
| `target.uid_address` | `0x1FF1E800` | UID 起始地址 |
| `target.uid_length` | `12` | UID 字节数 |
| `rtt.ranges` | 从 `0x24000000` 开始，长度 `524288` | 默认 RTT 搜索范围，共 512 KiB |

更换目标芯片时请核对芯片手册并修改对应地址与内存范围；RTT 搜索范围需覆盖控制块实际所在 RAM 区域，也可在 `rtt_read` 调用中传入 `ranges` 或 `address` 覆盖。

## 命令行示例

```powershell
.\target\release\h7tool_mcp.exe --config .\config.json --list-hid-devices
.\target\release\h7tool_mcp.exe --config .\config.json --probe-h7tool
.\target\release\h7tool_mcp.exe --config .\config.json --call device_info --arguments '{}'
.\target\release\h7tool_mcp.exe --config .\config.json --call swd_status --arguments '{}'
.\target\release\h7tool_mcp.exe --config .\config.json --call channel_transact --arguments '{"channel":768,"body_text":"pg_init()","dry_run":true}'
.\target\release\h7tool_mcp.exe --config .\config.json --call uart_transact --arguments '{"dry_run":true,"send_text":"Hi"}'
```

若 PowerShell 参数解析导致 JSON 引号丢失，可改用 MCP 客户端调用，或用 Python `subprocess` 以参数列表传递 JSON。

## 实机验证（2026-12-28，APP V2.34 / BOOT V2.06 / EMMC V2.33）

- `--probe-h7tool`（`tool_status`）：`hardware_model=1873`、`app_version=2.34`、UID `002B00223131510339333437`，测量值正常。
- `device_info`：`ok=true`，`hard_info=[17033,1,320,240,0]`、`tvcc_v=5`，10 路 `analog`（TVCC≈4.98V、NTC≈13.4kΩ、USB 5V≈4.86V 等）与 10 路 `adc` 全部返回。
- `swd_status`：当前未接目标，`dap_code_hex=0xFFFFFFFF`、`dap_connected=false`、`rdp_value_hex=0x40D00000`、`rap_value_hex=0x000040D0`、`re=0`、`ok=false`，符合预期。
- `channel_transact` 通道 `0x300`：`pg_init()` 与 `pg_read_mem(0xE000ED00,4)` 两次请求均收到合法 0x66 响应（`status=0`、`declared_length=1`、payload `FF`），调用后 `tool_status` 仍正常。
- UART/CAN/I²C/SPI/RTT 在 V2.34 下仅确认 `_G` 中相关 Lua 函数存在（`uart_recive`、`can_bus`、`i2c_bus`、`spi_bus` 等），本轮未做实机总线收发。

## 限制与安全提示

- **MCP 不暴露危险或未验证的 Lua API**：不提供 `esp32_at`、`pg_enter_debug`、`pg_detect_ic`、`qspi_readid`、`i2c_sniff`、`read_bus`、`save_param`、`gpio_pwm_out`、`irq_ctrl`、`pg_reset_pin` 等函数。探测期间曾因无参调用这批函数导致固件阻塞约 15 分钟（全部 HID 请求超时），后自行恢复；若设备再次无响应，请重新插拔 USB 或断电重启。
- `channel_transact` 的 0x66 协议来自 PC 2.3.4 静态逆向，仅 `0x300` 真机验证；其余通道需要固件处于对应状态机才可能应答，并可能有副作用（烧录、显示缓存、文件写入等）。
- CAN/UART/RTT 助手在 PC 2.3.4 中“不经 Lua 小程序”的高速直传具体通道尚未定位；本服务现有总线工具仍走 0x64 上传 Lua 脚本 + 0x61 打印轮询的兼容路径。
- 无目标时 `pg_read_uid` 可能返回 `re=1` 与固定占位 UID，不能只信其 `re`；请结合 `swd_status` 的 `dap_connected` 判断。
- 单条 HID 报告内 Lua 脚本最多 1005 字节（16 字节帧头 + 1 字节 NUL + 2 字节 CRC）；超长会被拒绝而非截断。
- 设备路径需独占：官方上位机运行时会占用 HID 接口。

## 目录结构

```text
H7Tool-MCP/
├── Cargo.toml / Cargo.lock     Rust crate（bin + lib: h7tool_mcp）
├── src/
│   ├── main.rs                 CLI 入口与动作分派
│   ├── lib.rs                  crate 根与安全约束（forbid unwrap/expect/panic/indexing）
│   ├── error.rs                BridgeError 与 Result 别名
│   ├── json_util.rs            无 panic 的 JSON 参数读取与范围校验
│   ├── protocol.rs             CRC16、0x61 重组、0x66 帧编解码、0xC8 流重组、噪声过滤、内存输出解析
│   ├── hid.rs                  Windows SetupAPI/HID + OVERLAPPED 传输层（唯一允许 unsafe 的模块）
│   ├── hid_stub.rs             非 Windows 平台的占位实现
│   ├── lua_templates.rs        UART/CAN/I2C/SPI/RTT Lua 模板
│   ├── advanced.rs             总线事务与 RTT 参数校验、脚本生成、诊断解析
│   ├── firmware.rs             V2.34 device_info/swd_status 脚本与解析、0x66 通道事务封装
│   ├── schemas.rs              9 个核心工具 schema + 内嵌 advancedtools.json
│   ├── server.rs               JSON-RPC 分派、stdio 帧循环、工具执行
│   └── selftest.rs             内置回归测试（--self-test）
├── tests/protocol_and_safety.rs  集成测试：自测通过、畸形输入无 panic、stdio 帧错误
├── skills/h7tool-hardware/     AI Skill（SKILL.md 与 agents/openai.yaml）
├── plugins/
│   ├── dsh-h7tool/             DeepSeek Harness 插件（内嵌 Skill + 14 工具 + 可执行文件）
│   └── mcp-h7tool/             MCP stdio 包装器（Skill 资源 + 工具转发）
├── advancedtools.json          5 个高级总线/RTT 工具 schema
├── verify_protocol.py          stdio 协议与 dry-run 验证脚本
├── config.json                 适配器、目标与 RTT 配置
├── README.md                   本文件
└── LICENSE                     GNU GPL v3
```

## 更新记录

### 0.3.0（2026-12-28）

- 新增 function 0x66 数据通道支持：通道分类、请求帧构造（`0x42bfe8` 语义）、响应解析（`0x4460b8` 语义）、流长度判定（`0x444eb4`/`0x4453ec` 语义）、跨报告/`0xc8` 前缀/粘包重组（`0x4468a4`/`0x4459f8` 语义）。
- 新增工具 `channel_transact`、`device_info`、`swd_status`，工具总数 11 → 14。
- `run_lua_script` 过滤固件 `[WiFi]` 启动噪声行；`tool_status` 的 `register_map` 更新为 V2.34 验证说明。
- 新增 0x66 帧、流重组、V2.34 Lua 解析回归测试与 `verify_protocol.py` 0x66 干跑检查。
- 移除 C++ 源码、CMake/Doxygen 配置、nlohmann/json 依赖及历史说明文档，仓库仅保留 Rust 实现。

### 0.2.1（2026-11-05，C++ 版历史）

- 仅解析 Lua 打印通道 0；按 32 位大端长度重组跨报告 function 0x61 响应并校验整帧 CRC；增加分片、填充、CRC 损坏与二进制通道回归用例。

## 许可证

GPL-3.0-or-later，见 [LICENSE](LICENSE)。
