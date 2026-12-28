// Registration and bundled-tool smoke tests for dsh-h7tool.
//
// Run the suite from the plugin directory with `node --test test/plugin.test.mjs`.
// The tool cases call the bundled executable with dry_run=true, so they never
// open a HID device while still proving the package is self-contained.

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFile, stat } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'

const pluginRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const repoRoot = resolve(pluginRoot, '..', '..')
const plugin = await import(pathToFileURL(join(pluginRoot, 'lib', 'index.js')).href)

// ---- 测试辅助，最小 Cordis 上下文与工具查找 ----

/**
 * 构造只记录注册结果的假 Cordis 上下文。
 *
 * @returns {{skills: {register: Function}, tools: {register: Function}, workingDirectory: {ensure: Function}, skillsList: Array, toolsList: Array}} 测试上下文。
 */
function fakeContext() {
  const skills = []
  const tools = []
  return {
    skills: { register: (definition) => skills.push(definition) },
    tools: { register: (definition) => tools.push(definition) },
    workingDirectory: { ensure: async () => repoRoot },
    skillsList: skills,
    toolsList: tools,
  }
}

/**
 * 按名称取出已注册工具，缺失时直接断言失败。
 *
 * @param ctx - fakeContext 返回的测试上下文。
 * @param {string} name - 工具名。
 * @returns {Record<string, any>} 注册的工具定义。
 */
function tool(ctx, name) {
  const found = ctx.toolsList.find((definition) => definition.name === name)
  assert.ok(found, `missing ${name}`)
  return found
}

// ---- 注册、打包与 dry-run 测试 ----

test('registers the H7-TOOL skill and 14 tools on the host layer', () => {
  const ctx = fakeContext()
  plugin.apply(ctx, { workspaceRoot: repoRoot })
  assert.equal(plugin.name, 'dsh-h7tool')
  assert.deepEqual(plugin.inject, ['tools', 'skills', 'workingDirectory'])
  assert.equal(ctx.skillsList.length, 1)
  assert.equal(ctx.skillsList[0].name, 'h7tool-hardware')
  assert.match(ctx.skillsList[0].content, /dsh-h7tool/)
  // 核对工具顺序、数量与 channel_transact 的 required 字段。
  assert.equal(ctx.toolsList.length, 14)
  assert.deepEqual(
    ctx.toolsList.map((definition) => definition.name),
    [
      'bridge_status',
      'tool_status',
      'tool_registers',
      'read_memory',
      'target_probe',
      'target_identity',
      'device_info',
      'swd_status',
      'channel_transact',
      'uart_transact',
      'rtt_read',
      'can_transact',
      'i2c_transact',
      'spi_transact',
    ],
  )
  const channel = tool(ctx, 'channel_transact')
  assert.deepEqual(channel.parameters.required, ['channel'])
})

test('bundles the real H7-TOOL MCP executable', async () => {
  // 核对 binary.json 的版本/字节数/配置说明，并重新计算 SHA-256 校验。
  const binary = join(pluginRoot, 'bin', process.platform === 'win32' ? 'h7tool_mcp.exe' : 'h7tool_mcp')
  const info = await stat(binary)
  assert.ok(info.size > 100 * 1024, `executable too small: ${info.size}`)
  const metadata = JSON.parse(await readFile(join(pluginRoot, 'bin', 'binary.json'), 'utf8'))
  assert.equal(metadata.name, 'h7tool_mcp')
  assert.equal(metadata.version, '0.3.0')
  assert.equal(metadata.bytes, info.size)
  const hash = createHash('sha256').update(await readFile(binary)).digest('hex')
  assert.equal(metadata.sha256, hash)
  assert.equal(metadata.config, 'bin/config.json')
})

test('runs dry-run tool calls through the bundled executable', async () => {
  // 所有调用均传 dry_run=true，因此不会打开 HID 设备。
  const ctx = fakeContext()
  plugin.apply(ctx, { workspaceRoot: repoRoot })
  const channel = tool(ctx, 'channel_transact')
  const channelPlan = await channel.execute(
    { channel: 0x300, body_text: 'pg_init()', dry_run: true },
    { agent: undefined, signal: undefined },
  )
  assert.equal(channelPlan.dry_run, true)
  assert.equal(channelPlan.channel, '0x0300')
  assert.equal(channelPlan.channel_class, 'dap_exchange')
  assert.equal(channelPlan.frame_bytes, 23)
  assert.equal(channelPlan.body_bytes, 9)

  const uart = tool(ctx, 'uart_transact')
  const uartPlan = await uart.execute(
    { dry_run: true, send_text: 'Hi' },
    { agent: undefined, signal: undefined },
  )
  assert.equal(uartPlan.dry_run, true)
  assert.ok(uartPlan.script_bytes + 19 <= 1024)
  assert.match(uartPlan.script, /H7TOOL_UART_BEGIN/)

  // 非法通道必须被 Rust 服务拒绝，并由插件转换为抛错。
  await assert.rejects(
    channel.execute({ channel: 0x9999, dry_run: true }, { agent: undefined, signal: undefined }),
    /channel|0x66/i,
  )
})
