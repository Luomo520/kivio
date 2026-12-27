import { describe, expect, it } from 'vitest'
import type { ToolCallRecord } from './types'
import {
  codeExecDescription,
  extractPartialJsonStringField,
  formatCodeExecStats,
  isCodeExecToolCall,
  parseCodeExecView,
  stripSubCallsLedger,
} from './codeExecView'

function makeCodeExec(overrides: Partial<ToolCallRecord> = {}): ToolCallRecord {
  return {
    id: 'ce-1',
    toolName: 'code_exec',
    source: 'native',
    status: 'completed',
    ...overrides,
  }
}

describe('extractPartialJsonStringField', () => {
  it('extracts description from complete or mid-stream partial JSON', () => {
    expect(extractPartialJsonStringField('{"description":"Scan 12 files","code":"const a = 1', 'description'))
      .toBe('Scan 12 files')
    expect(extractPartialJsonStringField('{"description":"Scanning workspace', 'description'))
      .toBe('Scanning workspace')
  })

  it('decodes escapes and ignores incomplete trailing escapes while streaming', () => {
    expect(extractPartialJsonStringField('{"description":"Check \\"api\\"\\\\v1\\nok', 'description'))
      .toBe('Check "api"\\v1\nok')
    expect(extractPartialJsonStringField('{"description":"Half escape\\', 'description'))
      .toBe('Half escape')
    expect(extractPartialJsonStringField('{"description":"Unicode \\u0041 and \\u00', 'description'))
      .toBe('Unicode A and ')
  })

  it('ignores nested "description" tokens inside earlier string fields such as code', () => {
    const raw = '{"code":"const obj = { \\"description\\": \\"not this\\" };","description":"Real title"}'
    expect(extractPartialJsonStringField(raw, 'description')).toBe('Real title')

    const partialBeforeReal = '{"code":"const obj = { \\"description\\": \\"not this\\" };'
    expect(extractPartialJsonStringField(partialBeforeReal, 'description')).toBe('')
  })
})

describe('codeExecDescription & isCodeExecToolCall', () => {
  it('recognizes code_exec by canonical name, structured type, and toolDraft', () => {
    expect(isCodeExecToolCall(makeCodeExec())).toBe(true)
    expect(isCodeExecToolCall(makeCodeExec({ toolName: 'other', structured_content: { type: 'code_exec' } }))).toBe(true)
    expect(isCodeExecToolCall(makeCodeExec({ toolName: 'other', structured_content: { toolDraft: { toolName: 'code_exec' } } }))).toBe(true)
    expect(isCodeExecToolCall(makeCodeExec({ toolName: 'bash' }))).toBe(false)
  })

  it('prefers structured description, then toolDraft description, then parsed/partial arguments', () => {
    expect(codeExecDescription(makeCodeExec({
      structured_content: { type: 'code_exec', description: 'Live title', toolDraft: { description: 'Draft title' } },
      arguments: '{"description":"Arg title"}',
    }))).toBe('Live title')

    expect(codeExecDescription(makeCodeExec({
      structured_content: { toolDraft: { toolName: 'code_exec', phase: 'generating_arguments', description: 'Streaming draft' } },
      arguments: '{"_kivioToolDraft":true}',
    }))).toBe('Streaming draft')

    expect(codeExecDescription(makeCodeExec({
      arguments: '{"description":"Partial stream title","code":"await tools.glob(',
    }))).toBe('Partial stream title')
  })
})

describe('formatCodeExecStats', () => {
  it('formats in-progress and partial call ratios with compact duration', () => {
    expect(formatCodeExecStats({
      totalCalls: 6,
      completedCalls: 4,
      runningCalls: 2,
      failedCalls: 0,
      skippedCalls: 0,
      elapsedMs: 320,
    })).toBe('4/6 calls · 320ms')

    expect(formatCodeExecStats({
      totalCalls: 6,
      completedCalls: 6,
      runningCalls: 0,
      failedCalls: 0,
      skippedCalls: 0,
      elapsedMs: 1250,
    })).toBe('6 calls · 1.3s')

    expect(formatCodeExecStats({
      totalCalls: 1,
      completedCalls: 1,
      runningCalls: 0,
      failedCalls: 0,
      skippedCalls: 0,
      elapsedMs: 0,
    }, 45)).toBe('1 call · 45ms')
  })
})

describe('stripSubCallsLedger & parseCodeExecView', () => {
  it('strips Rust attributed, self-closing, and truncated <sub_calls_ledger> appendices cleanly', () => {
    const attributed = 'Summary: 3 files updated\n\n<sub_calls_ledger count="3" failed="0" elapsed_ms="45">\n#1 read success 12ms a.ts\n</sub_calls_ledger>'
    expect(stripSubCallsLedger(attributed, true)).toBe('Summary: 3 files updated')
    expect(stripSubCallsLedger(attributed, false)).toBe(attributed)

    const selfClosing = 'Pure JS result\n\n<sub_calls_ledger count="0" failed="0" elapsed_ms="12" />'
    expect(stripSubCallsLedger(selfClosing, false)).toBe('Pure JS result')
    expect(stripSubCallsLedger(selfClosing, true)).toBe('Pure JS result')
    expect(stripSubCallsLedger('<sub_calls_ledger count="0" failed="0" elapsed_ms="12" />', false)).toBe('')

    const truncated = 'TypeError: x is not a function\n\n<sub_calls_ledger count="12" failed="1" elapsed_ms="900">\n#1 read success 10ms\n#2 edit…'
    expect(stripSubCallsLedger(truncated, true)).toBe('TypeError: x is not a function')

    const ledgerOnly = '<sub_calls_ledger count="1" failed="0" elapsed_ms="10">\n#1 read success 10ms\n</sub_calls_ledger>'
    expect(stripSubCallsLedger(ledgerOnly, true)).toBe('')

    // Mid-line prose mention is never stripped.
    const prose = 'Note: keep <sub_calls_ledger> intact in prose.'
    expect(stripSubCallsLedger(prose, true)).toBe(prose)
  })

  it('projects full structured view including subCalls, touchedFiles, steer, and cancelled flags', () => {
    const view = parseCodeExecView(makeCodeExec({
      status: 'cancelled',
      arguments: JSON.stringify({ description: 'Batch audit', code: '  const files = await tools.glob({ pattern: "*.ts" });\n  return files.length;' }),
      result_preview: 'Partial result\n\n<sub_calls_ledger count="2" failed="0" elapsed_ms="410">\n#1 glob success 15ms\n</sub_calls_ledger>',
      structured_content: {
        type: 'code_exec',
        description: 'Batch audit',
        stats: { totalCalls: 6, completedCalls: 3, runningCalls: 0, failedCalls: 0, skippedCalls: 3, maxCalls: 64, elapsedMs: 410, cpuMs: 12 },
        subCalls: [
          { seq: 1, tool: 'glob', source: 'native', status: 'completed', durationMs: 15, summary: '12 matches' },
          { seq: 2, tool: 'read', source: 'native', status: 'cancelled', durationMs: 8, summary: 'stopped' },
        ],
        subCallsTruncated: true,
        steerInterrupted: true,
        cancelled: true,
        abortReason: 'Stopped before call #4 due to user steer',
        touchedFiles: { read: ['src/a.ts'], modified: ['src/b.ts'], unbounded: false },
      },
    }))

    expect(view).toMatchObject({
      description: 'Batch audit',
      code: '  const files = await tools.glob({ pattern: "*.ts" });\n  return files.length;',
      stats: { totalCalls: 6, completedCalls: 3, elapsedMs: 410, maxCalls: 64, cpuMs: 12 },
      subCallsTruncated: true,
      steerInterrupted: true,
      cancelled: true,
      abortReason: 'Stopped before call #4 due to user steer',
      touchedFiles: { read: ['src/a.ts'], modified: ['src/b.ts'], unbounded: false },
      outputText: 'Partial result',
    })
    expect(view?.subCalls).toEqual([
      { seq: 1, tool: 'glob', source: 'native', serverId: undefined, status: 'completed', durationMs: 15, summary: '12 matches', error: undefined },
      { seq: 2, tool: 'read', source: 'native', serverId: undefined, status: 'cancelled', durationMs: 8, summary: 'stopped', error: undefined },
    ])
  })
})
