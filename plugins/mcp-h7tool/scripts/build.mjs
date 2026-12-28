#!/usr/bin/env node
// Regenerate the embedded skill and tool schemas for mcp-h7tool.
//
// Run `node scripts/build.mjs` from the plugin directory. The script reads
// repository skills/h7tool-hardware/SKILL.md (single source of truth) and a built
// h7tool_mcp executable queried through MCP tools/list. It writes the following
// committed files so installing never requires a build step.
// - skill-source/SKILL.md (verbatim copy)
// - generated/skill-content.mjs
// - generated/tool-definitions.mjs

import { spawnSync } from 'node:child_process'
import { copyFile, mkdir, readFile, stat, writeFile } from 'node:fs/promises'
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

// ---- 路径与 Skill 源文件 ----
const here = dirname(fileURLToPath(import.meta.url))
const pluginRoot = resolve(here, '..')
const repoRoot = resolve(pluginRoot, '..', '..')

const skillPath = process.env.H7TOOL_SKILL_PATH
  ? resolve(process.env.H7TOOL_SKILL_PATH)
  : join(repoRoot, 'skills', 'h7tool-hardware', 'SKILL.md')

// ---- 第 1 段 复制 Skill 原文并解析 YAML frontmatter ----
// skill-source/SKILL.md 保留完整原文；generated 模块仅导出 description 与正文。
await mkdir(join(pluginRoot, 'skill-source'), { recursive: true })
await copyFile(skillPath, join(pluginRoot, 'skill-source', 'SKILL.md'))

const raw = await readFile(skillPath, 'utf8')
const match = /^---\r?\n([\s\S]*?)\r?\n---\r?\n?/.exec(raw)
if (!match) throw new Error(`${skillPath}: missing YAML frontmatter`)
const descriptionLine = match[1].split(/\r?\n/).find((line) => line.startsWith('description:'))
if (!descriptionLine) throw new Error(`${skillPath}: frontmatter has no description`)
const description = descriptionLine.slice('description:'.length).trim().replace(/^["']|["']$/g, '')
if (!description) throw new Error(`${skillPath}: frontmatter description is empty`)
const body = raw.slice(match[0].length).trim() + '\n'

// 生成文件写入注释标记，避免被误认为手改源文件。

// ---- 第 2 段 生成 Skill 内容模块 ----
await mkdir(join(pluginRoot, 'generated'), { recursive: true })
await writeFile(
  join(pluginRoot, 'generated', 'skill-content.mjs'),
  `// Generated from skill-source/SKILL.md by scripts/build.mjs.\n// Do not edit by hand; edit skills/h7tool-hardware/SKILL.md and rebuild.\n\nexport const skillDescription = ${JSON.stringify(description)}\nexport const skillContent = ${JSON.stringify(body)}\n`,
  'utf8',
)

// ---- 第 3 段 查询 tools/list 并生成工具 schema 模块 ----
const binary = await locateBinary()
const configPath = join(repoRoot, 'config.json')
const tools = await queryTools(binary, configPath)
await writeFile(
  join(pluginRoot, 'generated', 'tool-definitions.mjs'),
  `// Generated from the h7tool_mcp MCP tools/list response by scripts/build.mjs.\n// Do not edit by hand; rebuild after changing the Rust tool schemas.\n\nexport const tools = ${JSON.stringify(tools, undefined, 2)}\n`,
  'utf8',
)
console.log(`wrote generated/skill-content.mjs and generated/tool-definitions.mjs (${tools.length} tools) from ${skillPath}`)

// ---- 辅助函数 ----

/**
 * 通过 MCP stdio 向可执行文件发送 initialize / tools/list 并返回工具数组。
 *
 * @param {string} executable - `h7tool_mcp` 可执行文件路径。
 * @param {string} config - 传给 `--config` 的配置文件路径。
 * @returns {Promise<Array<Record<string, unknown>>>} 服务返回的 14 个工具定义。
 * @throws {Error} 子进程启动失败、非零退出或响应缺少 `result.tools` 时抛出。
 */
async function queryTools(executable, config) {
  const requests = [
    { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18' } },
    { jsonrpc: '2.0', id: 2, method: 'tools/list' },
  ]
  const input = requests.map((request) => JSON.stringify(request)).join('\n') + '\n'
  const result = spawnSync(executable, ['--config', config], {
    input,
    encoding: 'utf8',
    timeout: 30_000,
    windowsHide: true,
  })
  if (result.error) throw result.error
  if (result.status !== 0) {
    throw new Error(`h7tool_mcp tools/list failed (exit ${result.status}): ${result.stderr || ''}`)
  }
  const responses = result.stdout
    .split(/\r?\n/)
    .filter((line) => line.trim() !== '')
    .map((line) => JSON.parse(line))
  const list = responses.find((response) => response.id === 2)
  if (!list || !list.result || !Array.isArray(list.result.tools)) {
    throw new Error('h7tool_mcp tools/list response is missing result.tools')
  }
  return list.result.tools
}

/**
 * 依次按环境变量 → 已打包 bin/ → 仓库 release/debug → 仓库根 → PATH
 * 的顺序查找可执行文件。
 *
 * @returns {Promise<string>} 首个存在的 `h7tool_mcp` 可执行文件路径。
 * @throws {Error} 显式环境变量指向缺失文件或全部候选都不存在时抛出。
 */
async function locateBinary() {
  const explicit = process.env.H7TOOL_MCP_BINARY
  if (typeof explicit === 'string' && explicit.trim() !== '') {
    const candidate = isAbsolute(explicit) ? explicit : resolve(process.cwd(), explicit)
    if (await isFile(candidate)) return candidate
    throw new Error(`H7TOOL_MCP_BINARY points to a missing file: ${candidate}`)
  }
  const name = process.platform === 'win32' ? 'h7tool_mcp.exe' : 'h7tool_mcp'
  const candidates = [
    join(pluginRoot, 'bin', name),
    join(repoRoot, 'target', 'release', name),
    join(repoRoot, 'target', 'debug', name),
    join(repoRoot, name),
  ]
  for (const candidate of candidates) if (await isFile(candidate)) return candidate
  for (const directory of (process.env.PATH ?? '').split(delimiter)) {
    if (directory === '') continue
    const candidate = join(directory, name)
    if (await isFile(candidate)) return candidate
  }
  throw new Error(
    'h7tool_mcp executable not found. Build it with "cargo build --release" or set H7TOOL_MCP_BINARY.',
  )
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

