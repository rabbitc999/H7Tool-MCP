#!/usr/bin/env node
// MCP stdio wrapper for the H7-TOOL MCP.
//
// It exposes the 14 H7-TOOL tools plus the embedded `h7tool-hardware` skill as
// an MCP resource. Every tools/call is forwarded to the bundled
// h7tool_mcp.exe via its `--call` CLI, so this wrapper never re-implements
// protocol or hardware behavior. JSON-RPC 2.0 over stdio, one JSON per line;
// logs go to stderr and never pollute protocol output.

import { spawn } from 'node:child_process'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { skillDescription, skillContent } from './generated/skill-content.mjs'
import { tools } from './generated/tool-definitions.mjs'

// ---- 常量与运行环境 ----
// 插件根目录用于定位内置可执行文件与默认配置；环境变量可覆盖二者。
const root = dirname(fileURLToPath(import.meta.url))
const binary =
  process.env.H7TOOL_MCP_BINARY ||
  join(root, 'bin', process.platform === 'win32' ? 'h7tool_mcp.exe' : 'h7tool_mcp')
const configPath = resolve(process.env.H7TOOL_CONFIG || join(root, 'bin', 'config.json'))
const serverVersion = '0.3.0'
const SKILL_URI = 'h7tool://skill/h7tool-hardware'

// ---- 调用内置 h7tool_mcp 可执行文件完成工具转发 ----

/**
 * 以 `--call` CLI 模式运行一次 `h7tool_mcp` 子进程并收集输出。
 *
 * 只通过 stdin/stdout/stderr 管道通信，不继承父进程终端；Windows 下隐藏
 * 控制台窗口，避免弹窗干扰 MCP 客户端。
 *
 * @param {string[]} argumentsList - 传给可执行文件的参数（不含可执行文件路径）。
 * @returns {Promise<{exitCode: number, stdout: string, stderr: string}>} 退出码与原始输出。
 */
function runH7Tool(argumentsList) {
  return new Promise((resolveRun, reject) => {
    const child = spawn(binary, ['--config', configPath, ...argumentsList], {
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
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
    child.on('close', (exitCode) => {
      resolveRun({ exitCode: exitCode ?? -1, stdout, stderr })
    })
  })
}

/**
 * 调用一个 H7-TOOL 工具并将其结果转换为 MCP `tools/call` 结果。
 *
 * 流程分为三段，依次校验工具名并启动子进程，把非零退出码/平台错误转换为
 * 带原始错误文本的异常，然后解析 `--call` 输出的 MCP 结果。其中
 * `isError=true` 原样传递，成功时把 text 中的 JSON 重新缩进后返回。
 *
 * @param {string} name - 工具名，必须存在于生成的工具列表中。
 * @param {Record<string, unknown>} args - 工具参数对象；缺省按空对象传递。
 * @returns {Promise<{content: Array<{type: string, text: string}>, isError?: boolean}>} MCP 工具结果。
 * @throws {Error} 未知工具、子进程失败、非 JSON 输出或工具返回 `isError=true` 时抛出。
 */
async function callTool(name, args) {
  const definition = tools.find((tool) => tool.name === name)
  if (!definition) throw new Error(`unknown tool: ${name}`)
  const argumentsText = JSON.stringify(args ?? {})
  const result = await runH7Tool(['--call', name, '--arguments', argumentsText])
  if (result.exitCode !== 0) {
    // 可执行文件失败时优先解析 stderr 上的 JSON 错误，否则保留原始文本。
    let message = result.stderr.trim() || `h7tool_mcp exited with code ${result.exitCode}`
    try {
      const parsed = JSON.parse(result.stderr)
      if (typeof parsed.error === 'string') message = parsed.error
    } catch {
      // Keep the raw stderr text when it is not the documented JSON error.
    }
    throw new Error(message)
  }
  // 解析 --call 输出，失败时保留 isError，成功时将内层 JSON 文本重新格式化。
  let payload
  try {
    payload = JSON.parse(result.stdout)
  } catch {
    throw new Error(`h7tool_mcp returned non-JSON output for ${name}`)
  }
  // The `--call` mode prints the MCP tool result, an object holding a content
  // array of { type, text } items and an optional isError flag.
  if (Array.isArray(payload.content)) {
    const text = payload.content
      .map((item) => (item && typeof item.text === 'string' ? item.text : ''))
      .filter((item) => item !== '')
      .join('\n')
    if (payload.isError === true) {
      return { content: [{ type: 'text', text: text || 'H7-TOOL tool failed' }], isError: true }
    }
    if (text !== '') {
      try {
        const parsed = JSON.parse(text)
        return { content: [{ type: 'text', text: JSON.stringify(parsed, null, 2) }] }
      } catch {
        return { content: [{ type: 'text', text }] }
      }
    }
  }
  return { content: [{ type: 'text', text: JSON.stringify(payload, null, 2) }] }
}

// ---- JSON-RPC 2.0 响应与请求分派 ----

/**
 * 向 stdout 写出一条 JSON-RPC 2.0 响应；成功时带 `result`，失败时带 `error`。
 *
 * @param {string|number|null} id - 请求 ID；解析失败或通知可为 null。
 * @param {unknown} result - 成功结果对象（错误时为 null）。
 * @param {{code: number, message: string}|undefined} error - JSON-RPC 错误对象。
 * @returns {void}
 */
function reply(id, result, error) {
  process.stdout.write(`${JSON.stringify({ jsonrpc: '2.0', id, ...(error ? { error } : { result }) })}\n`)
}

/**
 * 分派单条 JSON-RPC 请求并返回结果对象；通知在调用前已被忽略。
 *
 * 支持 `initialize`、`ping`、`tools/list`、`resources/list`、`resources/read`
 * 与 `tools/call`；未知方法抛出带 `rpcCode=-32601` 的错误，未知资源抛出
 * `rpcCode=-32602` 的错误。工具调用失败保留原始错误消息，由调用方包装成
 * JSON-RPC 错误响应。
 *
 * @param {Record<string, any>} message - 已解析的 JSON-RPC 消息，必须带 `id`。
 * @returns {Promise<unknown>} 对应方法的 `result` 负载。
 */
async function handle(message) {
  const isNotification = message.id === undefined || message.id === null
  if (isNotification) return undefined
  const id = message.id
  const params = message.params && typeof message.params === 'object' ? message.params : {}
  switch (message.method) {
    case 'initialize':
      return {
        protocolVersion: typeof params.protocolVersion === 'string' ? params.protocolVersion : '2024-11-05',
        capabilities: { tools: {}, resources: {} },
        serverInfo: { name: 'h7tool-mcp', version: serverVersion },
      }
    case 'ping':
      return {}
    case 'tools/list':
      return { tools }
    case 'resources/list':
      return {
        resources: [
          {
            uri: SKILL_URI,
            name: 'h7tool-hardware',
            description: skillDescription,
            mimeType: 'text/markdown',
          },
        ],
      }
    case 'resources/read': {
      const uri = typeof params.uri === 'string' ? params.uri : SKILL_URI
      if (uri !== SKILL_URI) {
        const error = new Error(`unknown resource: ${uri}`)
        error.rpcCode = -32602
        throw error
      }
      return { contents: [{ uri, mimeType: 'text/markdown', text: skillContent }] }
    }
    case 'tools/call': {
      const name = typeof params.name === 'string' ? params.name : ''
      return await callTool(name, params.arguments)
    }
    default: {
      const error = new Error(`unknown method: ${String(message.method)}`)
      error.rpcCode = -32601
      throw error
    }
  }
}

// ---- stdio 逐行 JSON 帧循环 ----
// 缓冲区只保留最后一段未换行的片段；每个完整行独立解析，通知直接忽略，
// 请求异步处理以便工具子进程不阻塞后续读取。

let buffer = ''
process.stdin.setEncoding('utf8')
process.stdin.on('data', (chunk) => {
  buffer += chunk
  const lines = buffer.split(/\r?\n/)
  buffer = lines.pop() ?? ''
  for (const line of lines) {
    if (!line.trim()) continue
    // 解析错误返回 -32700；非对象或数组返回 -32600，避免把非法 JSON 带进分派。
    let message
    try {
      message = JSON.parse(line)
    } catch {
      reply(null, null, { code: -32700, message: 'Parse error' })
      continue
    }
    if (message === null || typeof message !== 'object' || Array.isArray(message)) {
      reply(null, null, { code: -32600, message: 'Invalid Request' })
      continue
    }
    // 通知（无 id）不需要响应；未知通知按 MCP 约定静默忽略。
    if (message.id === undefined || message.id === null) {
      // Notifications never receive a response; unknown ones are ignored.
      continue
    }
    // 工具调用可能启动子进程，使用 Promise 链保证异常被转换回 JSON-RPC 错误。
    Promise.resolve()
      .then(() => handle(message))
      .then(
        (result) => reply(message.id, result),
        (error) => {
          const code = Number.isInteger(error?.rpcCode) ? error.rpcCode : -32000
          reply(message.id, null, { code, message: error instanceof Error ? error.message : String(error) })
        },
      )
  }
})
// 输入结束时处理缓冲区中剩余的最后一个完整请求，避免丢失无结尾换行的帧。
process.stdin.on('end', () => {
  if (buffer.trim()) {
    try {
      const message = JSON.parse(buffer)
      if (message && message.id !== undefined && message.id !== null) {
        Promise.resolve()
          .then(() => handle(message))
          .then(
            (result) => reply(message.id, result),
            (error) => reply(message.id, null, { code: -32000, message: String(error?.message ?? error) }),
          )
      }
    } catch {
      reply(null, null, { code: -32700, message: 'Parse error' })
    }
  }
})
