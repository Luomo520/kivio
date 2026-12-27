// Pure view-model & streaming argument projection for `code_exec` tool cards.
// Kept out of TSX components to satisfy `react-refresh/only-export-components` and enable direct unit tests.
import type { ToolCallRecord, ToolCallStatus } from './types'
import { canonicalToolName, formatWorkDuration, toolDisplayArguments } from './segments'
import { normalizeToolCallStatus } from './toolStatus'

export interface CodeExecStats {
  totalCalls: number
  completedCalls: number
  runningCalls: number
  failedCalls: number
  skippedCalls: number
  maxCalls?: number
  elapsedMs: number
  cpuMs?: number
}

export interface CodeExecSubCall {
  seq: number
  tool: string
  source?: string
  serverId?: string
  status: ToolCallStatus
  durationMs: number
  summary?: string
  error?: string
}

export interface CodeExecTouchedFiles {
  read: string[]
  modified: string[]
  unbounded: boolean
}

export interface CodeExecView {
  description: string
  code: string
  draftPhase?: string
  draftArgumentChars?: number
  stats: CodeExecStats | null
  subCalls: CodeExecSubCall[]
  subCallsTruncated: boolean
  steerInterrupted: boolean
  cancelled: boolean
  abortReason?: string
  touchedFiles: CodeExecTouchedFiles | null
  outputText: string
}

function asObject(value: unknown): Record<string, unknown> | null {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null
}

function asString(value: unknown): string {
  return typeof value === 'string' ? value : ''
}

function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}

function asNonNegativeInt(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0
    ? Math.floor(value)
    : 0
}

function asStringArray(value: unknown): string[] {
  if (!Array.isArray(value)) return []
  return value
    .filter((item): item is string => typeof item === 'string' && item.trim().length > 0)
    .map((item) => item.trim())
}

/** True when a tool call represents native `code_exec` (including streaming draft records). */
export function isCodeExecToolCall(toolCall: ToolCallRecord): boolean {
  if (canonicalToolName(toolCall) === 'code_exec') return true
  const structured = asObject(toolCall.structured_content ?? toolCall.structuredContent)
  if (structured?.type === 'code_exec') return true
  const draft = asObject(structured?.toolDraft)
  return draft?.toolName === 'code_exec'
}

/**
 * Scan a possibly incomplete JSON string literal starting at `quoteIndex` (the opening `"`).
 * Decodes valid JSON escapes and stops safely before any truncated escape at the end of a stream.
 */
function readJsonStringToken(
  raw: string,
  quoteIndex: number,
): { value: string; nextIndex: number; complete: boolean } {
  let out = ''
  let i = quoteIndex + 1
  const len = raw.length
  while (i < len) {
    const ch = raw[i]
    if (ch === '"') {
      return { value: out, nextIndex: i + 1, complete: true }
    }
    if (ch === '\\') {
      if (i + 1 >= len) return { value: out, nextIndex: len, complete: false }
      const esc = raw[i + 1]
      switch (esc) {
        case '"': out += '"'; i += 2; break
        case '\\': out += '\\'; i += 2; break
        case '/': out += '/'; i += 2; break
        case 'b': out += '\b'; i += 2; break
        case 'f': out += '\f'; i += 2; break
        case 'n': out += '\n'; i += 2; break
        case 'r': out += '\r'; i += 2; break
        case 't': out += '\t'; i += 2; break
        case 'u': {
          if (i + 6 > len) return { value: out, nextIndex: len, complete: false }
          const hex = raw.slice(i + 2, i + 6)
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) {
            return { value: out, nextIndex: len, complete: false }
          }
          out += String.fromCharCode(parseInt(hex, 16))
          i += 6
          break
        }
        default:
          out += esc
          i += 2
          break
      }
      continue
    }
    out += ch
    i += 1
  }
  return { value: out, nextIndex: len, complete: false }
}

function skipWs(raw: string, index: number): number {
  let i = index
  while (i < raw.length && (raw[i] === ' ' || raw[i] === '\t' || raw[i] === '\n' || raw[i] === '\r')) {
    i += 1
  }
  return i
}

/** Skip a top-level JSON value (string, nested object/array, or primitive) when walking partial JSON. */
function skipJsonValue(raw: string, start: number): number {
  const len = raw.length
  if (start >= len) return len
  const first = raw[start]
  if (first === '"') {
    return readJsonStringToken(raw, start).nextIndex
  }
  if (first === '{' || first === '[') {
    let depth = 0
    let i = start
    while (i < len) {
      const ch = raw[i]
      if (ch === '"') {
        i = readJsonStringToken(raw, i).nextIndex
        continue
      }
      if (ch === '{' || ch === '[') depth += 1
      else if (ch === '}' || ch === ']') {
        depth -= 1
        if (depth === 0) return i + 1
      }
      i += 1
    }
    return len
  }
  let i = start
  while (i < len && raw[i] !== ',' && raw[i] !== '}' && raw[i] !== ']') {
    i += 1
  }
  return i
}

/**
 * Extract a top-level string field from partial/streaming JSON without false matches inside
 * other fields (such as a `"code"` string containing `"description": "..."`).
 */
export function extractPartialJsonStringField(raw: string, fieldName: string): string {
  const len = raw.length
  let i = skipWs(raw, 0)
  if (i >= len || raw[i] !== '{') return ''
  i += 1
  while (i < len) {
    i = skipWs(raw, i)
    if (i >= len || raw[i] === '}') return ''
    if (raw[i] === ',') {
      i += 1
      continue
    }
    if (raw[i] !== '"') return ''
    const key = readJsonStringToken(raw, i)
    if (!key.complete) return ''
    i = skipWs(raw, key.nextIndex)
    if (i >= len || raw[i] !== ':') return ''
    i = skipWs(raw, i + 1)
    if (i >= len) return ''
    if (key.value === fieldName) {
      if (raw[i] !== '"') return ''
      return readJsonStringToken(raw, i).value
    }
    i = skipJsonValue(raw, i)
  }
  return ''
}

function rawArgumentStrings(toolCall: ToolCallRecord): string[] {
  const candidates = [
    toolCall.arguments,
    toolCall.args,
    toolCall.input,
    toolCall.argument_preview,
    toolCall.argumentPreview,
    toolCall.argumentsPreview,
  ]
  return candidates.filter((item): item is string => typeof item === 'string' && item.trim().length > 0)
}

/** Resolve the human-readable `description` for `code_exec` across draft, running, and final states. */
export function codeExecDescription(toolCall: ToolCallRecord): string {
  const structured = asObject(toolCall.structured_content ?? toolCall.structuredContent)
  const fromStructured = asString(structured?.description).trim()
  if (fromStructured) return fromStructured
  const fromDraft = asString(asObject(structured?.toolDraft)?.description).trim()
  if (fromDraft) return fromDraft
  if (toolCall.sensitive) return ''
  const parsed = toolDisplayArguments(toolCall)
  const fromParsed = asString(parsed?.description).trim()
  if (fromParsed) return fromParsed
  for (const raw of rawArgumentStrings(toolCall)) {
    const partial = extractPartialJsonStringField(raw, 'description').trim()
    if (partial) return partial
  }
  return ''
}

function extractScriptCode(toolCall: ToolCallRecord): string {
  if (toolCall.sensitive) return ''
  const parsed = toolDisplayArguments(toolCall)
  if (parsed?._kivioToolDraft === true) return ''
  const fromParsed = asString(parsed?.code)
  if (fromParsed.trim()) return fromParsed
  for (const raw of rawArgumentStrings(toolCall)) {
    const partial = extractPartialJsonStringField(raw, 'code')
    if (partial) return partial
  }
  return ''
}

function parseStats(raw: unknown): CodeExecStats | null {
  const obj = asObject(raw)
  if (!obj) return null
  const totalCalls = asNonNegativeInt(obj.totalCalls ?? obj.total_calls)
  const completedCalls = asNonNegativeInt(obj.completedCalls ?? obj.completed_calls)
  const runningCalls = asNonNegativeInt(obj.runningCalls ?? obj.running_calls)
  const failedCalls = asNonNegativeInt(obj.failedCalls ?? obj.failed_calls)
  const skippedCalls = asNonNegativeInt(obj.skippedCalls ?? obj.skipped_calls)
  const maxCalls = asNumber(obj.maxCalls ?? obj.max_calls)
  const elapsedMs = asNonNegativeInt(obj.elapsedMs ?? obj.elapsed_ms)
  const cpuMs = asNumber(obj.cpuMs ?? obj.cpu_ms)
  return {
    totalCalls,
    completedCalls,
    runningCalls,
    failedCalls,
    skippedCalls,
    maxCalls: maxCalls !== undefined && maxCalls > 0 ? Math.floor(maxCalls) : undefined,
    elapsedMs,
    cpuMs: cpuMs !== undefined && cpuMs >= 0 ? Math.floor(cpuMs) : undefined,
  }
}

function parseSubCalls(raw: unknown): CodeExecSubCall[] {
  if (!Array.isArray(raw)) return []
  return raw.flatMap((item, index): CodeExecSubCall[] => {
    const obj = asObject(item)
    if (!obj) return []
    const tool = asString(obj.tool).trim()
    if (!tool) return []
    const seq = asNumber(obj.seq)
    return [{
      seq: seq !== undefined && seq > 0 ? Math.floor(seq) : index + 1,
      tool,
      source: asString(obj.source).trim() || undefined,
      serverId: asString(obj.serverId ?? obj.server_id).trim() || undefined,
      status: normalizeToolCallStatus(asString(obj.status) || 'completed'),
      durationMs: asNonNegativeInt(obj.durationMs ?? obj.duration_ms),
      summary: asString(obj.summary).trim() || undefined,
      error: asString(obj.error).trim() || undefined,
    }]
  })
}

function parseTouchedFiles(raw: unknown): CodeExecTouchedFiles | null {
  const obj = asObject(raw)
  if (!obj) return null
  const read = asStringArray(obj.read)
  const modified = asStringArray(obj.modified)
  const unbounded = obj.unbounded === true
  if (!read.length && !modified.length && !unbounded) return null
  return { read, modified, unbounded }
}

const SELF_CLOSING_LEDGER_RE = /(?:^|\n+)<sub_calls_ledger(?:\s[^>\n]*)?\/>\s*$/
const COMPLETE_LEDGER_RE = /(?:^|\n+)<sub_calls_ledger(?:\s[^>\n]*)?(?:\/>|>[\s\S]*?<\/sub_calls_ledger>)\s*$/
const TRUNCATED_LEDGER_RE = /(?:^|\n+)<sub_calls_ledger(?:\s[^>\n]*)?>[\s\S]*$/

/**
 * Strip trailing `<sub_calls_ledger ...>` appendices emitted by Rust (`code_exec/mod.rs`).
 * Always strips self-closing `count="0"` ledgers; when structured `subCalls` are rendered
 * separately, also strips full attributed and 1000-char-truncated trailing ledgers.
 */
export function stripSubCallsLedger(rawOutput: string, hasStructuredSubCalls: boolean): string {
  const trimmed = rawOutput.trim()
  if (!trimmed) return ''
  if (!hasStructuredSubCalls) {
    return trimmed.replace(SELF_CLOSING_LEDGER_RE, '').trim()
  }
  const withoutComplete = trimmed.replace(COMPLETE_LEDGER_RE, '').trim()
  if (withoutComplete !== trimmed) return withoutComplete
  return trimmed.replace(TRUNCATED_LEDGER_RE, '').trim()
}

function extractOutputText(toolCall: ToolCallRecord, hasStructuredSubCalls: boolean, isDraft: boolean): string {
  if (isDraft) return ''
  const raw =
    toolCall.result_preview
    ?? toolCall.resultPreview
    ?? (typeof toolCall.result === 'string'
      ? toolCall.result
      : typeof toolCall.output === 'string'
        ? toolCall.output
        : toolCall.result != null
          ? JSON.stringify(toolCall.result, null, 2)
          : toolCall.output != null
            ? JSON.stringify(toolCall.output, null, 2)
            : '')
  if (typeof raw !== 'string') return ''
  return stripSubCallsLedger(raw, hasStructuredSubCalls)
}

/** Format compact live stats (e.g. `4/6 calls · 320ms` or `6 calls · 1.2s`). */
export function formatCodeExecStats(
  stats: CodeExecStats | null,
  fallbackDurationMs?: number,
): string {
  const parts: string[] = []
  if (stats && stats.totalCalls > 0) {
    if (stats.runningCalls > 0 || stats.completedCalls < stats.totalCalls) {
      parts.push(`${stats.completedCalls}/${stats.totalCalls} calls`)
    } else {
      parts.push(`${stats.totalCalls} ${stats.totalCalls === 1 ? 'call' : 'calls'}`)
    }
  }
  const elapsedMs = stats && stats.elapsedMs > 0
    ? stats.elapsedMs
    : (fallbackDurationMs && fallbackDurationMs > 0 ? fallbackDurationMs : 0)
  if (elapsedMs > 0) {
    parts.push(formatWorkDuration(elapsedMs, 'en'))
  }
  return parts.join(' · ')
}

/** Parse a `code_exec` ToolCallRecord into its compact UI view model. */
export function parseCodeExecView(toolCall: ToolCallRecord): CodeExecView | null {
  if (!isCodeExecToolCall(toolCall)) return null
  const structured = asObject(toolCall.structured_content ?? toolCall.structuredContent)
  const draft = asObject(structured?.toolDraft)
  const draftPhase = asString(draft?.phase).trim() || undefined
  const draftArgumentChars = asNumber(draft?.argumentChars ?? draft?.argument_chars)
  const stats = parseStats(structured?.stats)
  const subCalls = parseSubCalls(structured?.subCalls ?? structured?.sub_calls)
  const subCallsTruncated = Boolean(structured?.subCallsTruncated ?? structured?.sub_calls_truncated)
  const steerInterrupted = Boolean(structured?.steerInterrupted ?? structured?.steer_interrupted)
  const cancelled = Boolean(structured?.cancelled)
  const abortReason = asString(structured?.abortReason ?? structured?.abort_reason).trim() || undefined
  const touchedFiles = parseTouchedFiles(structured?.touchedFiles ?? structured?.touched_files)
  const isDraft = Boolean(draft) && stats === null && subCalls.length === 0
  return {
    description: codeExecDescription(toolCall),
    code: extractScriptCode(toolCall),
    draftPhase,
    draftArgumentChars: draftArgumentChars !== undefined ? Math.floor(draftArgumentChars) : undefined,
    stats,
    subCalls,
    subCallsTruncated,
    steerInterrupted,
    cancelled,
    abortReason,
    touchedFiles,
    outputText: extractOutputText(toolCall, subCalls.length > 0, isDraft),
  }
}
