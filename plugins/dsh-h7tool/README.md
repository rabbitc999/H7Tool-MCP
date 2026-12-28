# dsh-h7tool

DeepSeek Harness 插件，用于让 DeepSeek 直接操作 H7-TOOL 调试器，读取调试器与目标信息、执行 UART/CAN/I²C/SPI 总线事务、访问 SEGGER RTT，并调用固件 V2.34 的只读硬件接口与 function 0x66 数据通道。插件内嵌 `h7tool-hardware` Skill、14 个工具，以及**真实的 H7-TOOL MCP 可执行文件**（`bin/h7tool_mcp.exe`）与默认配置，安装后不依赖仓库路径或系统 `PATH`。

## 包含什么

| 组成 | 说明 |
| --- | --- |
| `h7tool-hardware` Skill | 来自仓库 `skills/h7tool-hardware/SKILL.md`，写作前自动进入模型上下文；构建时附带 DSH 工具使用说明。 |
| `bridge_status` / `tool_status` | 只读枚举 HID、读取调试器 UID/版本/测量值。 |
| `tool_registers` / `read_memory` | 读取保持寄存器与有界目标内存。 |
| `target_probe` / `target_identity` | 读取配置中的 IDCODE/CPUID/UID 并推断目标连接。 |
| `device_info` / `swd_status` | V2.34 只读硬件信息、10 路模拟量/ADC、SWD DAP 状态查询。 |
| `channel_transact` | function 0x66 数据通道单次收发；支持 `dry_run`。 |
| `uart_transact` / `can_transact` / `i2c_transact` / `spi_transact` | 总线事务；均支持 `dry_run` 生成计划。 |
| `rtt_read` | 查找或使用 SEGGER RTT 控制块并读取一个 up-buffer。 |
| `bin/h7tool_mcp.exe` | 当前版本的 H7-TOOL MCP 可执行文件，由 `npm run package` 复制；`bin/binary.json` 记录版本、大小、SHA-256 与配置来源。 |
| `bin/config.json` | 打包时复制到插件内的默认配置；目标地址与 RTT 范围可按需修改。 |

插件以 host-plane 行注册，工具进入全局工具层，Skill 进入全局 Skill 层，所有 agent preset 都能继承，不需要修改某个预设。工具调用通过 `h7tool_mcp.exe --config ... --call TOOL --arguments JSON` 转发，协议、参数校验与 HID 安全边界完全由 Rust 实现。

## 安装

插件包必须是“已打包”状态，因此需要先构建 Rust 可执行文件并运行打包脚本。

```powershell
cargo build --release
cd plugins/dsh-h7tool
node scripts/package.mjs
```

`bin/h7tool_mcp.exe` 约 0.9 MiB，按 `.gitignore` 不进入 Git；每次需要安装自包含插件时重新运行打包脚本。打包脚本会按 `H7TOOL_MCP_BINARY` / 行配置 `binary` → 仓库 `target/release/` → `target/debug/` → 仓库根目录 → `PATH` 的顺序查找可执行文件。

然后在 DeepSeek Harness 中任选一种方式安装。

1. 使用**界面（推荐）**，在侧边栏 **Plugins → Add plugin → Install a third-party plugin** 中填入本目录的绝对路径，例如
   `D:\Desktop\Workspace\H7Tool-MCP\plugins\dsh-h7tool`。界面会执行 pnpm 安装、把 `dsh-h7tool` 加入 profile bundles，并在 HMR 可用时立即装载。
2. 使用**命令行**。

   ```powershell
   dsh plugin --profile desktop add "link:D:\Desktop\Workspace\H7Tool-MCP\plugins\dsh-h7tool"
   ```

   当前 CLI 在安装带 `dsh.bundle.patch` 的包时会把 `dsh-h7tool` 追加到 profile 的 `dsh.profile.bundles`。如果目标版本没有自动追加，手工在 `~/.dsh/profiles/<profile>/package.json` 的 `dsh.profile.bundles` 末尾加入 `"dsh-h7tool"`，配置 HMR 会重新组合。

安装后新开一个会话（或让 HMR 完成重组），Skill 目录会出现 `h7tool-hardware`，工具列表会出现上述 14 个工具。

> 桌面版 profile 由 Electron 应用管理。安装包操作最好在应用内 Plugins 页面完成；使用 `dsh plugin` 时不要同时让应用执行其他插件操作。

## 配置

profile 的 `cordis.patch.yml` 可以覆盖该行配置，字段都是可选的。

```yaml
- id: h7tool
  config:
    binary: 'D:\tools\h7tool_mcp.exe'       # 默认使用插件自带 bin/h7tool_mcp.exe
    configPath: 'D:\work\h7tool-config.json' # 默认使用插件自带 bin/config.json
    workspaceRoot: 'D:\work\demo'           # 没有 agent 工作目录时的兜底
    timeoutMs: 120000                       # 单次工具进程超时（默认 120 秒，最大 900 秒）
    maxOutputChars: 12000                   # 工具结果截断上限（保留头尾）
```

`configPath` 指向的 JSON 与仓库根目录 `config.json` 结构一致，包含 `adapter`（VID/PID/接口/超时/unit）、`limits.max_read_memory_bytes`、`target`（IDCODE/CPUID/UID 地址）与 `rtt.ranges`。更换目标芯片或 RTT RAM 范围时请复制并修改配置，而不是把地址硬编码进提示词。

## 开发与验证

```powershell
cd plugins/dsh-h7tool
node scripts/build.mjs          # 重新生成 lib/skill-content.js 与 lib/tool-definitions.js
node scripts/package.mjs        # 重新生成并打包可执行文件与默认配置
node --test test/plugin.test.mjs
```

测试覆盖插件注册（1 个 Skill + 14 个工具）、可执行文件确实在包内且哈希匹配、`channel_transact` / `uart_transact` 的 `dry_run` 调用、非法通道参数报错。测试不会打开真实 HID 设备。

修改 `skills/h7tool-hardware/SKILL.md` 或 Rust 工具 schema 后必须重新运行 `node scripts/build.mjs`（或 `package.mjs`），并提交生成后的 `lib/skill-content.js` 与 `lib/tool-definitions.js`；`bin/` 下的可执行文件、配置与元数据不提交。

## 设计边界

- 插件只调用 H7-TOOL MCP 二进制，不重新实现 HID 协议、Lua 生成或 CRC 校验。
- 除 `bridge_status` 与 `dry_run=true` 外，工具调用会打开 HID 设备；调用前需关闭官方 H7-TOOL PC 上位机。
- 工具结果按 `maxOutputChars` 截断，保留头尾；完整输出不落盘。
- `channel_transact` 仅通道 `0x300` 在 APP V2.34 真机验证，其余通道可能有副作用；不暴露危险或未验证的 Lua API。
- 打包后的插件是平台相关的，`bin/h7tool_mcp.exe` 来自当前 Windows x64 构建。其他平台需要自行构建对应可执行文件并重新运行 `package.mjs`。
