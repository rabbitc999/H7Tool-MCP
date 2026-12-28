#!/usr/bin/env node
// Prepare an installable mcp-h7tool package. The script regenerates the
// embedded skill and tool schemas, copies the real h7tool_mcp executable and
// default config into bin/, and records what was copied in bin/binary.json.
//
// Run the script from the plugin directory with `node scripts/package.mjs`.

import { createHash } from 'node:crypto'
import { copyFile, mkdir, readFile, stat, writeFile } from 'node:fs/promises'
import { spawnSync } from 'node:child_process'
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

// ---- 第 1 段 先运行构建脚本刷新 Skill 与工具 schema ----
const here = dirname(fileURLToPath(import.meta.url))
const pluginRoot = resolve(here, '..')
const repoRoot = resolve(pluginRoot, '..', '..')

const build = spawnSync(process.execPath, [join(here, 'build.mjs')], { stdio: 'inherit' })
if (build.status !== 0) process.exit(build.status ?? 1)

// ---- 第 2 段 复制真实可执行文件到 bin/（大小与 mtime 相同则复用） ----
const source = await locateBinary()
const sourceInfo = await stat(source)
const binDir = join(pluginRoot, 'bin')
await mkdir(binDir, { recursive: true })
const filename = process.platform === 'win32' ? 'h7tool_mcp.exe' : 'h7tool_mcp'
const destination = join(binDir, filename)
const existing = await stat(destination).catch(() => undefined)
if (existing === undefined || existing.size !== sourceInfo.size || existing.mtimeMs < sourceInfo.mtimeMs) {
  await copyFile(source, destination)
  console.log(`copied ${source} -> ${destination} (${formatBytes(sourceInfo.size)})`)
} else {
  console.log(`kept ${destination} (${formatBytes(existing.size)})`)
}

// ---- 第 3 段 复制默认配置并写入可校验的 binary.json 元数据 ----
const configSource = join(repoRoot, 'config.json')
const configDestination = join(binDir, 'config.json')
await copyFile(configSource, configDestination)

const binaryInfo = await stat(destination)
const sha256 = await hashFile(destination)
const metadata = {
  name: 'h7tool_mcp',
  version: await readVersion(),
  source,
  file: `bin/${filename}`,
  bytes: binaryInfo.size,
  sha256,
  config: 'bin/config.json',
  packagedAt: new Date().toISOString(),
}
await writeFile(join(binDir, 'binary.json'), JSON.stringify(metadata, undefined, 2) + '\n', 'utf8')
console.log(`bundled h7tool_mcp ${metadata.version} (${formatBytes(metadata.bytes)}, sha256 ${sha256})`)

// ---- 辅助函数 ----

/**
 * 按优先级定位待打包的 `h7tool_mcp` 可执行文件。
 *
 * @returns {Promise<string>} 环境变量覆盖或仓库/ PATH 中的可执行文件路径。
 * @throws {Error} 显式环境变量指向缺失文件或没有任何候选时抛出。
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
 * 从根目录 Cargo.toml 读取 crate 版本号，用于 binary.json。
 *
 * @returns {Promise<string>} 版本字符串；读取或匹配失败时返回 `"unknown"`。
 */
async function readVersion() {
  try {
    const text = await readFile(join(repoRoot, 'Cargo.toml'), 'utf8')
    const match = /^version\s*=\s*"([^"]+)"/m.exec(text)
    return match ? match[1] : 'unknown'
  } catch {
    return 'unknown'
  }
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
 * 计算文件内容的 SHA-256 十六进制摘要。
 *
 * @param {string} file - 待哈希的文件路径。
 * @returns {Promise<string>} 64 位小写十六进制摘要。
 */
async function hashFile(file) {
  const hash = createHash('sha256')
  hash.update(await readFile(file))
  return hash.digest('hex')
}

/**
 * 将字节数格式化为 KiB 文本，用于打包日志与元数据展示。
 *
 * @param {number} bytes - 字节数。
 * @returns {string} 保留一位小数的 KiB 文本。
 */
function formatBytes(bytes) {
  return `${(bytes / 1024).toFixed(1)} KiB`
}
