// dsh-h7tool — DeepSeek Harness plugin for H7-TOOL hardware debugging.
//
// 模块结构如下。
// 1. 常量与插件标识，包括插件根目录、默认超时与输出截断上限。
// 2. apply 与 normalizeSettings，负责注册 Skill 和 14 个工具并规范化行配置。
// 3. createTool，负责把生成的 MCP 工具定义包装成 DSH host tool。
// 4. 路径解析与进程执行，负责定位内置可执行文件/配置并带超时运行 `--call`。

import { spawn } from 'node:child_process'
import { stat } from 'node:fs/promises'
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import { skillContent, skillDescription } from './skill-content.js'
import { toolDefinitions } from './tool-definitions.js'

// ---- 插件标识与默认限制 ----
export const name = 'dsh-h7tool'
export const inject = ['tools', 'skills', 'workingDirectory']

const PLUGIN_ROOT = dirname(dirname(fileURLToPath(import.meta.url)))

const DEFAULT_TIMEOUT_MS = 120_000
const MAX_TIMEOUT_MS = 900_000
const DEFAULT_MAX_OUTPUT_CHARS = 12_000

// ---- 注册 Skill 与 host tools ----

/**
 * Register the H7-TOOL skill and tools on the calling (host) context.
 *
 * 在 host-plane 注册 `h7tool-hardware` Skill 与全部生成的工具定义；所有
 * agent preset 都能继承，不需要修改具体预设。工具只转发到 `h7tool_mcp.exe`，
 * 本函数不主动访问硬件。
 *
 * @param ctx - Cordis context carrying `tools`, `skills`, and `workingDirectory`.
 * @param config - optional row configuration (binary, configPath, limits).
 */
export function apply(ctx, config = {}) {
  const settings = normalizeSettings(config)
  ctx.skills.register({
    name: 'h7tool-hardware',
    description: skillDescription,
    content: skillContent,
    invocation: { modelInvocable: true, userInvocable: true },
    provider: 'dsh-h7tool',
    source: 'runtime',
  })
  for (const definition of toolDefinitions) ctx.tools.register(createTool(definition, settings, ctx))
}

// ---- 行配置规范化 ----

/**
 * Validate row configuration once at mount time.
 * @param config - raw row configuration.
 * @returns normalized settings used by every tool call.
 */
function normalizeSettings(config) {
  const binary =
    typeof config.binary === 'string' && config.binary.trim() !== ''
      ? config.binary.trim()
      : undefined
  const configPath =
    typeof config.configPath === 'string' && config.configPath.trim() !== ''
      ? resolve(config.configPath.trim())
      : undefined
  const workspaceRoot =
    typeof config.workspaceRoot === 'string' && config.workspaceRoot.trim() !== ''
      ? resolve(config.workspaceRoot.trim())
      : undefined
  return {
    binary,
    configPath,
    workspaceRoot,
    timeoutMs: positiveInteger(config.timeoutMs, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS),
    maxOutputChars: positiveInteger(config.maxOutputChars, DEFAULT_MAX_OUTPUT_CHARS, 200_000),
  }
}

// ---- 工具包装与结果解析 ----

/**
 * Wrap one generated MCP tool definition as a DSH host tool.
 *
 * `execute` 按以下步骤执行，先解析会话工作目录，再定位可执行文件与配置，
 * 随后运行 `--call` 子进程，把非零退出码转换为 Error，最后解包 MCP 结果中的 JSON。
 *
 * @param definition - MCP tool definition from the generated module.
 * @param settings - normalized row configuration.
 * @param ctx - host context carrying `workingDirectory`.
 * @returns DSH tool definition with name/description/parameters/output/execute.
 */
function createTool(definition, settings, ctx) {
  return {
    name: definition.name,
    description:
      `${definition.description} Calls the bundled h7tool_mcp executable; ` +
      'dry_run=true validates parameters and builds the Lua/channel plan without opening HID.',
    parameters: definition.inputSchema,
    output: {
      schema: { type: 'object', additionalProperties: true },
      render: (_args, value) => [{ type: 'text', text: renderValue(value, settings.maxOutputChars) }],
    },
    // 工具执行包含 4 个步骤，依次为目录/路径解析、构造参数文本、运行子进程、解析结果。
    async execute(args, exec) {
      // 第 1 段 解析当前会话工作目录与可执行文件/配置文件路径。
      const cwd = await sessionCwd(ctx, exec, settings)
      const { binary, configPath } = await resolvePaths(settings, cwd)
      // 第 2 段 把参数 JSON 作为单个命令行参数传递，避免 shell 注入与转义问题。
      const argumentsText = JSON.stringify(args ?? {})
      const result = await runProcess(
        binary,
        ['--config', configPath, '--call', definition.name, '--arguments', argumentsText],
        {
          cwd,
          timeoutMs: settings.timeoutMs,
          signal: exec?.signal,
          maxOutputChars: settings.maxOutputChars,
        },
      )
      // 第 3 段 子进程失败/超时时优先取 stderr 的 JSON 错误文本。
      if (result.exitCode !== 0 || result.timedOut) {
        let message = result.stderr.trim() || `h7tool_mcp exited with code ${result.exitCode}`
        try {
          const parsed = JSON.parse(result.stderr)
          if (typeof parsed.error === 'string') message = parsed.error
        } catch {
          // Keep the raw stderr text when it is not the documented JSON error.
        }
        throw new Error(message)
      }
      // 第 4 段 解析 --call 输出的 MCP 结果并解包内层 JSON。
      let payload
      try {
        payload = JSON.parse(result.stdout)
      } catch {
        throw new Error(`h7tool_mcp returned non-JSON output for ${definition.name}`)
      }
      return unwrapToolResult(payload, definition.name)
    },
  }
}

/**
 * 解包 `--call` 返回的 MCP 工具结果对象。
 *
 * `isError=true` 时抛出带原始文本的 Error；成功时优先把 `content[0].text`
 * 解析为结构化 JSON，无法解析则保留 `{ text }`，非 MCP content 形状原样返回。
 *
 * @param {unknown} payload - 从 `--call` stdout 解析出的 MCP 工具结果。
 * @param {string} toolName - 工具名，仅用于错误消息。
 * @returns {unknown} 解包后的结构化结果或原始 payload。
 * @throws {Error} 工具返回 `isError=true` 时抛出。
 */
function unwrapToolResult(payload, toolName) {
  if (payload && Array.isArray(payload.content)) {
    const text = payload.content
      .map((item) => (item && typeof item.text === 'string' ? item.text : ''))
      .filter((item) => item !== '')
      .join('\n')
    if (payload.isError === true) throw new Error(text || `${toolName} failed`)
    if (text !== '') {
      try {
        return JSON.parse(text)
      } catch {
        return { text }
      }
    }
  }
  return payload
}

// ---- 工作目录、路径与配置解析 ----

/**
 * 获取本次工具调用使用的会话工作目录。
 *
 * 有 agent 时向 host 的 `workingDirectory.ensure` 请求；测试或没有 agent
 * 时退回行配置的 `workspaceRoot`，再退回进程当前目录。
 *
 * @param ctx - host context。
 * @param exec - 工具执行上下文，可能携带 `agent` 与 `signal`。
 * @param settings - 规范化后的行配置。
 * @returns {Promise<string>} 工作目录绝对路径。
 */
async function sessionCwd(ctx, exec, settings) {
  if (exec?.agent !== undefined) {
    return await ctx.workingDirectory.ensure(exec.agent, exec.signal)
  }
  return settings.workspaceRoot ?? process.cwd()
}

/**
 * 同时解析可执行文件与配置文件路径。
 *
 * @param settings - 规范化后的行配置。
 * @param cwd - 会话工作目录。
 * @returns {Promise<{binary: string, configPath: string}>} 两个绝对路径。
 * @throws {Error} 找不到可执行文件或显式配置不存在时抛出。
 */
async function resolvePaths(settings, cwd) {
  const binary = await findBinary(settings, cwd)
  if (binary === undefined) throw new Error(binaryNotFoundMessage(cwd))
  const configPath = await findConfig(settings, cwd)
  return { binary, configPath }
}

/**
 * 定位 `h7tool_mcp` 可执行文件。
 *
 * 查找优先级依次为行配置 `binary` / 环境变量 `H7TOOL_MCP_BINARY` → 插件自带
 * `bin/` → 会话目录祖先的 `target/release`、`target/debug` 与根目录 → PATH。
 *
 * @param settings - 规范化后的行配置。
 * @param cwd - 会话工作目录。
 * @returns {Promise<string|undefined>} 找到的路径；全部缺失时返回 undefined。
 */
async function findBinary(settings, cwd) {
  const explicit = settings.binary ?? process.env.H7TOOL_MCP_BINARY
  if (typeof explicit === 'string' && explicit.trim() !== '') {
    const candidate = isAbsolute(explicit) ? explicit : resolve(cwd, explicit)
    if (await isFile(candidate)) return candidate
    throw new Error(`H7-TOOL MCP executable not found at configured path: ${candidate}`)
  }
  const filename = process.platform === 'win32' ? 'h7tool_mcp.exe' : 'h7tool_mcp'
  const bundled = join(PLUGIN_ROOT, 'bin', filename)
  if (await isFile(bundled)) return bundled
  for (const root of ancestorRoots(cwd)) {
    for (const relative of [
      join('target', 'release', filename),
      join('target', 'debug', filename),
      filename,
    ]) {
      const candidate = join(root, relative)
      if (await isFile(candidate)) return candidate
    }
  }
  for (const directory of (process.env.PATH ?? '').split(delimiter)) {
    if (directory === '') continue
    const candidate = join(directory, filename)
    if (await isFile(candidate)) return candidate
  }
  return undefined
}

/**
 * 定位传给 `--config` 的配置文件。
 *
 * 查找优先级依次为行配置 `configPath` / 环境变量 `H7TOOL_CONFIG` → 插件自带
 * `bin/config.json` → 会话目录祖先的 `config.json` → 缺失时返回内置路径
 * 供可执行文件给出明确错误。
 *
 * @param settings - 规范化后的行配置。
 * @param cwd - 会话工作目录。
 * @returns {Promise<string>} 配置文件路径（可能不存在，由调用方或子进程报错）。
 */
async function findConfig(settings, cwd) {
  const explicit = settings.configPath ?? process.env.H7TOOL_CONFIG
  if (typeof explicit === 'string' && explicit.trim() !== '') {
    const candidate = isAbsolute(explicit) ? explicit : resolve(cwd, explicit)
    if (await isFile(candidate)) return candidate
    throw new Error(`H7-TOOL config not found: ${candidate}`)
  }
  const bundled = join(PLUGIN_ROOT, 'bin', 'config.json')
  if (await isFile(bundled)) return bundled
  for (const root of ancestorRoots(cwd)) {
    const candidate = join(root, 'config.json')
    if (await isFile(candidate)) return candidate
  }
  return bundled
}

/**
 * 收集目录及其最多 5 层父目录，用于从会话目录回溯仓库根源。
 *
 * @param {string} cwd - 起始目录。
 * @returns {string[]} 从当前目录向上排列的绝对路径数组。
 */
function ancestorRoots(cwd) {
  const roots = []
  let current = resolve(cwd)
  for (let depth = 0; depth < 6; depth += 1) {
    roots.push(current)
    const parent = dirname(current)
    if (parent === current) break
    current = parent
  }
  return roots
}

/**
 * 判断路径是否存在且为普通文件。
 *
 * @param {string} file - 待检查路径。
 * @returns {Promise<boolean>} 存在且为文件时为 true。
 */
async function isFile(file) {
  try {
    return (await stat(file)).isFile()
  } catch {
    return false
  }
}

/**
 * 构造可执行文件缺失时的用户可操作错误说明。
 *
 * @param {string} cwd - 已搜索的会话目录，用于提示搜索范围。
 * @returns {string} 包含构建、打包与环境变量选项的错误消息。
 */
function binaryNotFoundMessage(cwd) {
  return (
    'H7-TOOL MCP executable not found. Run "cargo build --release" in the repository and ' +
    '"npm run package" in dsh-h7tool to copy it into bin/, or set H7TOOL_MCP_BINARY / configure ' +
    `the dsh-h7tool row's binary field. The search also covered ${cwd} and its ancestors.`
  )
}

// ---- 子进程执行、超时清理与输出裁剪 ----

/**
 * 运行子进程并收集 stdout/stderr，支持超时强制结束与输出截断。
 *
 * 通过 `settled` 标记保证 Promise 只 resolve/reject 一次；超过 `timeoutMs`
 * 后把 `timedOut` 置真并调用 `killTree`，仍等待 close 事件返回退出信息。
 *
 * @param {string} command - 可执行文件路径。
 * @param {string[]} args - 参数列表。
 * @param {{cwd: string, timeoutMs: number, signal?: AbortSignal, maxOutputChars: number}} options - 执行选项。
 * @returns {Promise<{exitCode: number, stdout: string, stderr: string, timedOut: boolean}>} 子进程结果。
 */
function runProcess(command, args, options) {
  return new Promise((resolvePromise, rejectPromise) => {
    const child = spawn(command, args, {
      cwd: options.cwd,
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
      signal: options.signal,
    })
    let stdout = ''
    let stderr = ''
    let timedOut = false
    let settled = false
    const finish = (result) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      resolvePromise({
        ...result,
        stdout: clip(result.stdout, options.maxOutputChars),
        stderr: clip(result.stderr, options.maxOutputChars),
      })
    }
    const fail = (error) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      rejectPromise(error)
    }
    const timer = setTimeout(() => {
      timedOut = true
      killTree(child)
    }, options.timeoutMs)
    child.stdout.setEncoding('utf8')
    child.stderr.setEncoding('utf8')
    child.stdout.on('data', (chunk) => {
      stdout += chunk
    })
    child.stderr.on('data', (chunk) => {
      stderr += chunk
    })
    child.on('error', fail)
    child.on('close', (exitCode) => {
      finish({
        exitCode: Number.isInteger(exitCode) ? exitCode : -1,
        stdout,
        stderr,
        timedOut,
      })
    })
  })
}

/**
 * 尽力结束子进程及其子进程树。
 *
 * 先发送 SIGKILL；Windows 上再调用 `taskkill /T /F` 清理后代进程。所有失败
 * 都被忽略，因为这里只做超时后的最佳努力清理。
 *
 * @param {import('node:child_process').ChildProcess} child - 待结束的子进程。
 * @returns {void}
 */
function killTree(child) {
  try {
    child.kill('SIGKILL')
  } catch {
    // The child may already be gone; taskkill below covers descendants.
  }
  if (process.platform === 'win32' && Number.isInteger(child.pid)) {
    try {
      const killer = spawn('taskkill', ['/pid', String(child.pid), '/T', '/F'], {
        windowsHide: true,
        stdio: 'ignore',
      })
      killer.on('error', () => {})
    } catch {
      // Best-effort cleanup only.
    }
  }
}

/**
 * 超长文本裁剪会保留约 60% 头部与剩余尾部，中间插入截断说明。
 *
 * @param {unknown} text - 待处理文本；非字符串或未超限时原样返回。
 * @param {number} maxChars - 最大字符数。
 * @returns {unknown} 裁剪后的字符串或原值。
 */
function clip(text, maxChars) {
  if (typeof text !== 'string' || text.length <= maxChars) return text
  const head = Math.floor(maxChars * 0.6)
  const tail = maxChars - head
  return `${text.slice(0, head)}\n...[truncated ${text.length - maxChars} characters]...\n${text.slice(-tail)}`
}

/**
 * 把工具返回对象渲染为模型可读的缩进 JSON 文本。
 *
 * @param {unknown} value - 工具返回的结构化结果。
 * @param {number} maxChars - 渲染文本的最大字符数。
 * @returns {string} 截断后的 JSON 文本（不可序列化时退回 String）。
 */
function renderValue(value, maxChars) {
  let text
  try {
    text = JSON.stringify(value, undefined, 2) ?? String(value)
  } catch {
    text = String(value)
  }
  return clip(text, maxChars)
}

/**
 * 校验并限制正整数配置项；非法值（非整数、<=0）回退到默认值。
 *
 * @param {unknown} value - 行配置中的原始值。
 * @param {number} fallback - 缺省/非法时使用的值。
 * @param {number} max - 允许的最大值。
 * @returns {number} 规范化后的正整数。
 */
function positiveInteger(value, fallback, max) {
  if (!Number.isInteger(value) || value <= 0) return fallback
  return Math.min(value, max)
}
