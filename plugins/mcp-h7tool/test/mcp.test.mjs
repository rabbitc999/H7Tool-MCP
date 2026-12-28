import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { readFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const pluginRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const repoRoot = resolve(pluginRoot, '..', '..')

// ---- 测试辅助，启动包装器并收集逐行 JSON 响应 ----

/**
 * 启动 `server.mjs`，写入一组 JSON-RPC 请求行并等待进程结束。
 *
 * @param {Array<Record<string, unknown>>} requestLines - 逐行发送的 JSON-RPC 请求。
 * @returns {Promise<{code: number|null, responses: Array<Record<string, any>>, stderr: string}>} 退出码、解析后的响应与错误输出。
 */
function runServer(requestLines) {
  return new Promise((resolveRun, reject) => {
    const child = spawn(process.execPath, [join(pluginRoot, 'server.mjs')], {
      cwd: pluginRoot,
      env: { ...process.env, H7TOOL_CONFIG: join(pluginRoot, 'bin', 'config.json') },
      windowsHide: true,
      stdio: ['pipe', 'pipe', 'pipe'],
    })
    let stdout = ''
    let stderr = ''
    child.stdout.setEncoding('utf8')
    child.stderr.setEncoding('utf8')
    child.stdout.on('data', (chunk) => {
      stdout += chunk
    })
    child.stderr.on('data', (chunk) => {
      stderr += chunk
    })
    child.on('error', reject)
    child.on('close', (code) => {
      const responses = stdout
        .split(/\r?\n/)
        .filter((line) => line.trim() !== '')
        .map((line) => JSON.parse(line))
      resolveRun({ code, responses, stderr })
    })
    child.stdin.write(requestLines.map((request) => JSON.stringify(request)).join('\n') + '\n')
    child.stdin.end()
  })
}

// ---- 静态生成产物检查 ----

test('package contains original skill and generated copies', async () => {
  const source = await readFile(join(pluginRoot, 'skill-source', 'SKILL.md'), 'utf8')
  const skill = await readFile(join(pluginRoot, 'generated', 'skill-content.mjs'), 'utf8')
  const tools = await readFile(join(pluginRoot, 'generated', 'tool-definitions.mjs'), 'utf8')
  assert.match(source, /name: h7tool-hardware/)
  assert.match(skill, /skillContent/)
  assert.match(skill, /h7tool-hardware/)
  assert.match(tools, /export const tools = \[/)
  assert.match(tools, /"channel_transact"/)
  assert.match(tools, /"device_info"/)
})

// ---- 协议与 dry-run 转发集成测试（不访问真实硬件） ----

test('serves tools, skill resource, and forwards dry-run calls', async () => {
  const { code, responses, stderr } = await runServer([
    { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18' } },
    { jsonrpc: '2.0', method: 'notifications/initialized' },
    { jsonrpc: '2.0', id: 2, method: 'tools/list' },
    { jsonrpc: '2.0', id: 3, method: 'resources/list' },
    { jsonrpc: '2.0', id: 4, method: 'resources/read', params: { uri: 'h7tool://skill/h7tool-hardware' } },
    {
      jsonrpc: '2.0',
      id: 5,
      method: 'tools/call',
      params: { name: 'channel_transact', arguments: { channel: 2, body_hex: '41 42 43', dry_run: true } },
    },
    {
      jsonrpc: '2.0',
      id: 6,
      method: 'tools/call',
      params: { name: 'uart_transact', arguments: { dry_run: true, send_text: 'Hi' } },
    },
  ])
  // 逐项核对 initialize、工具列表、Skill 资源与两条 dry_run 计划。
  assert.equal(code, 0, stderr)
  assert.equal(responses.length, 6)
  assert.equal(responses[0].result.protocolVersion, '2025-06-18')
  assert.equal(responses[1].result.tools.length, 14)
  assert.ok(responses[1].result.tools.some((tool) => tool.name === 'channel_transact'))
  assert.equal(responses[2].result.resources[0].uri, 'h7tool://skill/h7tool-hardware')
  assert.match(responses[3].result.contents[0].text, /H7-TOOL/)
  const channelPlan = JSON.parse(responses[4].result.content[0].text)
  assert.equal(channelPlan.dry_run, true)
  assert.equal(channelPlan.channel, '0x0002')
  assert.equal(channelPlan.channel_class, 'upload')
  assert.equal(channelPlan.frame_bytes, 17)
  assert.equal(responses[4].result.isError, undefined)
  const uartPlan = JSON.parse(responses[5].result.content[0].text)
  assert.equal(uartPlan.dry_run, true)
  assert.ok(uartPlan.script_bytes + 19 <= 1024)
})
