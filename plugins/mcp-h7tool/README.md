# H7-TOOL MCP Server

这是一个标准 MCP stdio 服务，为 AI 操作 H7-TOOL 提供 14 个工具，并暴露内嵌的 `h7tool-hardware` Skill。服务本体是 Rust 编写的 `h7tool_mcp.exe`；本目录的 `server.mjs` 是轻量 Node 包装器，负责转发工具调用并额外提供 Skill 的 MCP 资源，不重新实现协议与硬件逻辑。

## 包含什么

| 组成 | 说明 |
| --- | --- |
| `h7tool-hardware` Skill | 来自仓库 `skills/h7tool-hardware/SKILL.md`，通过 `resources/list` 与 `resources/read` 暴露（`h7tool://skill/h7tool-hardware`）。 |
| `generated/tool-definitions.mjs` | 从 `h7tool_mcp.exe` 的 MCP `tools/list` 响应生成的 14 个工具 schema。 |
| `bin/h7tool_mcp.exe` | 当前版本的 H7-TOOL MCP 可执行文件，由 `npm run package` 复制；`bin/binary.json` 记录版本、大小、SHA-256 与配置来源。 |
| `bin/config.json` | 打包时复制的默认配置；实际硬件地址可按需修改或通过 `H7TOOL_CONFIG` 指定。 |
| `server.mjs` | MCP JSON-RPC 2.0 over stdio 包装器；每次 `tools/call` 通过 `h7tool_mcp.exe --call` 转发。 |

## 构建与打包

在仓库根目录先构建 Rust 可执行文件，再打包插件。

```powershell
cargo build --release
cd plugins/mcp-h7tool
node scripts/package.mjs
```

`package.mjs` 会依次完成以下工作。

1. 运行 `scripts/build.mjs`，它会复制仓库 `skills/h7tool-hardware/SKILL.md` 到 `skill-source/SKILL.md`，生成 `generated/skill-content.mjs`，并调用 `h7tool_mcp.exe --config config.json` 获取 `tools/list` 生成 `generated/tool-definitions.mjs`。
2. 定位 `h7tool_mcp.exe`，优先使用 `H7TOOL_MCP_BINARY`，其次查找仓库 `target/release/`、`target/debug/` 与 `PATH`。
3. 复制可执行文件为 `bin/h7tool_mcp.exe`、复制 `config.json` 为 `bin/config.json`，并写入 `bin/binary.json`。

`bin/` 下的可执行文件与元数据按 `.gitignore` 不进入 Git；需要安装自包含包时重新运行打包脚本。修改 `skills/h7tool-hardware/SKILL.md` 后必须重新运行 `node scripts/build.mjs` 或 `node scripts/package.mjs`，并提交更新后的 `generated/` 与 `skill-source/`。

## MCP 配置

### 方式一 使用 Node 包装器（带 Skill 资源）

```json
{
  "mcpServers": {
    "h7tool": {
      "command": "node",
      "args": ["D:/path/to/H7Tool-MCP/plugins/mcp-h7tool/server.mjs"],
      "env": {
        "H7TOOL_CONFIG": "D:/path/to/H7Tool-MCP/plugins/mcp-h7tool/bin/config.json"
      }
    }
  }
}
```

### 方式二 直接使用 Rust 服务（工具完整，但不含 Skill 资源）

```json
{
  "mcpServers": {
    "h7tool": {
      "command": "D:/path/to/H7Tool-MCP/target/release/h7tool_mcp.exe",
      "args": ["--config", "D:/path/to/H7Tool-MCP/config.json"]
    }
  }
}
```

服务使用 JSON-RPC 2.0 over stdio（包装器逐行 JSON，Rust 服务同时支持逐行 JSON 与 `Content-Length` 帧），日志写入 stderr，不污染协议输出。调用前请关闭官方 H7-TOOL PC 上位机，避免独占 HID 接口冲突。

## 环境变量

| 变量 | 说明 |
| --- | --- |
| `H7TOOL_MCP_BINARY` | 覆盖要启动的 `h7tool_mcp.exe` 路径。 |
| `H7TOOL_CONFIG` | 包装器传给 `--config` 的配置文件路径；默认 `bin/config.json`。 |
| `H7TOOL_SKILL_PATH` | 构建期覆盖 Skill 源文件路径。 |

若使用方式二直接连接 Rust 服务，请显式传入 `--config`；配置中的 `adapter`、`limits`、`target` 与 `rtt` 字段见仓库根目录 `README.md`。

## 工具与安全

14 个工具包括 `bridge_status`、`tool_status`、`tool_registers`、`read_memory`、`target_probe`、`target_identity`、`device_info`、`swd_status`、`channel_transact`、`uart_transact`、`can_transact`、`i2c_transact`、`spi_transact`、`rtt_read`。参数类型、范围和跨字段约束以 `tools/list` 返回的 schema 为准，服务端在打开设备前会再次校验。

- 总线工具与 `channel_transact` 的 `dry_run=true` 只校验参数并返回 Lua 计划 / 请求帧十六进制，不打开 HID。
- `bridge_status` 只枚举 HID；其余工具在 `dry_run=false` 时会访问设备。
- `channel_transact` 仅通道 `0x300` 在 APP V2.34 真机验证；其余通道可能有副作用。
- 不暴露危险或未验证的 Lua API；详见根目录 `README.md` 的「限制与安全提示」。

## 开发与验证

```powershell
cd plugins/mcp-h7tool
node scripts/build.mjs          # 重新生成 Skill 与工具 schema（需要已构建的 h7tool_mcp.exe）
node scripts/package.mjs        # 重新生成并打包可执行文件与默认配置
node --test test/mcp.test.mjs   # 验证 Skill/schema 生成、资源读取与 dry-run 工具调用
```

测试不会访问真实硬件，只验证包装器协议、Skill 资源和 `channel_transact` / `uart_transact` 的 `dry_run` 路径。

## 设计边界

- 协议、HID 传输与工具语义完全由 Rust 服务实现；本包装器只做 MCP 协议适配和 Skill 资源暴露。
- 工具结果直接透传或重新缩进 JSON；失败时保留 `isError=true` 与原始错误文本。
- 默认配置随包复制，但硬件地址与目标芯片相关字段应按照实际目标调整。
- 打包产物与平台相关，`bin/h7tool_mcp.exe` 来自当前 Windows x64 构建；其他平台需自行构建对应可执行文件。
