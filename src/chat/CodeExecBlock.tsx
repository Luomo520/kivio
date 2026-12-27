import { type ReactNode, useMemo, useState } from 'react'
import { AlertCircle, ChevronDown, CircleSlash, XCircle } from 'lucide-react'
import type { ToolCallRecord, ToolCallStatus } from './types'
import { useWorkDisclosure } from './workDisclosure'
import { ChatDisclosureBody } from './ChatDisclosureBody'
import { HistoricalToolResult } from './HistoricalToolResult'
import { ToolCodeEvalIcon } from '../components/ToolActionIcons'
import { useT, type I18n } from '../components/i18n'
import { normalizeToolCallStatus } from './toolStatus'
import { formatWorkDuration, toolRecordId } from './segments'
import {
  formatCodeExecStats,
  parseCodeExecView,
  stripSubCallsLedger,
  type CodeExecSubCall,
} from './codeExecView'

export interface CodeExecBlockProps {
  toolCall: ToolCallRecord
  defaultOpen?: boolean
  sources?: ReactNode
}

function fill(template: string, values: Record<string, string | number>): string {
  return Object.entries(values).reduce(
    (acc, [key, value]) => acc.replace(`{${key}}`, () => String(value)),
    template,
  )
}

function subCallStatusSymbol(status: ToolCallStatus): { glyph: string; label: string; tone: string } {
  switch (status) {
    case 'completed':
    case 'success':
      return { glyph: '✓', label: 'ok', tone: 'text-success' }
    case 'running':
    case 'pending':
      return { glyph: '…', label: 'running', tone: 'text-muted-foreground animate-pulse' }
    case 'error':
      return { glyph: '✗', label: 'error', tone: 'text-danger' }
    case 'cancelled':
      return { glyph: '⊘', label: 'cancelled', tone: 'text-muted-foreground' }
    case 'skipped':
      return { glyph: '–', label: 'skipped', tone: 'text-muted-foreground' }
  }
}

function subCallLabel(sub: CodeExecSubCall): string {
  return sub.serverId ? `${sub.serverId}/${sub.tool}` : sub.tool
}

function lineCountLabel(t: I18n, text: string): string {
  const count = text ? text.split('\n').length : 0
  return count === 1 ? t.toolCardCodeExecLineOne : fill(t.toolCardCodeExecLines, { n: count })
}

function cleanPath(path: string): string {
  return path.replace(/^(\\\\\?\\|\/\/\?\/)/, '')
}

function CodeExecHeaderIcon({
  status,
  cancelled,
}: {
  status: ToolCallStatus
  cancelled: boolean
}) {
  if (cancelled) {
    return (
      <XCircle
        className="shrink-0 text-neutral-400 dark:text-neutral-500"
        size={14}
        strokeWidth={1.9}
      />
    )
  }
  if (status === 'error') {
    return (
      <AlertCircle
        className="shrink-0 text-neutral-400 dark:text-neutral-500"
        size={14}
        strokeWidth={1.9}
      />
    )
  }
  if (status === 'skipped') {
    return (
      <CircleSlash
        className="shrink-0 text-neutral-400 dark:text-neutral-500"
        size={14}
        strokeWidth={1.9}
      />
    )
  }
  return (
    <ToolCodeEvalIcon
      size={14}
      strokeWidth={1.85}
      className={`shrink-0 text-neutral-400 dark:text-neutral-500${status === 'running' ? ' animate-pulse' : ''}`}
    />
  )
}

function CollapsibleCodeSection({
  label,
  meta,
  open,
  onToggle,
  children,
}: {
  label: string
  meta?: string
  open: boolean
  onToggle: () => void
  children: ReactNode
}) {
  return (
    <div>
      <button
        type="button"
        aria-expanded={open}
        onClick={onToggle}
        className="inline-flex items-center gap-1 rounded text-[11px] font-medium text-muted-foreground transition-colors hover:text-foreground"
      >
        <ChevronDown
          aria-hidden="true"
          size={11}
          className={`shrink-0 transition-transform ${open ? '' : '-rotate-90'}`}
        />
        <span>{label}</span>
        {meta && <span className="font-normal tabular-nums text-faint">· {meta}</span>}
      </button>
      {open && <div className="mt-1">{children}</div>}
    </div>
  )
}

export function CodeExecBlock({ toolCall, defaultOpen = false, sources }: CodeExecBlockProps) {
  const t = useT()
  const rawStatus = normalizeToolCallStatus(toolCall.status)
  const view = useMemo(() => parseCodeExecView(toolCall), [toolCall])
  const [open, setOpen] = useWorkDisclosure('tool', toolRecordId(toolCall), defaultOpen)
  const [codeOpen, setCodeOpen] = useState(false)
  const [outputOpen, setOutputOpen] = useState<boolean | null>(null)

  if (!view) return null

  const isRunning = rawStatus === 'running' || rawStatus === 'pending'
  const isCancelled = rawStatus === 'cancelled' || (!isRunning && view.cancelled)
  const isError = rawStatus === 'error' && !isCancelled
  const statsLabel = formatCodeExecStats(
    view.stats,
    toolCall.durationMs ?? toolCall.duration_ms,
  )
  const statsTitle = view.stats
    ? [
        view.stats.maxCalls ? `${view.stats.totalCalls}/${view.stats.maxCalls} max calls` : '',
        view.stats.cpuMs !== undefined ? `CPU ${formatWorkDuration(view.stats.cpuMs, 'en')}` : '',
      ].filter(Boolean).join(' · ') || undefined
    : undefined
  const deferred = !view.outputText ? toolCall.deferredToolResult : undefined
  const hasOutput = Boolean(view.outputText || deferred)
  const effectiveOutputOpen = outputOpen ?? (view.subCalls.length === 0 && !deferred)
  const hasSubCalls = view.subCalls.length > 0
  const cleanedError = stripSubCallsLedger(toolCall.error ?? '', hasSubCalls)
  const errorText = isError ? cleanedError : ''
  const cancelNote = isCancelled ? (view.abortReason || cleanedError) : ''
  const statusNote = isCancelled ? cancelNote : (view.abortReason || '')
  const modifiedFiles = view.touchedFiles?.modified ?? []
  const hasDetails = Boolean(
    view.subCalls.length > 0
    || view.code
    || hasOutput
    || sources
    || modifiedFiles.length > 0
    || statusNote
    || errorText,
  )

  return (
    <div
      className="not-prose mb-1 min-w-0 text-[12px] leading-5 text-neutral-500"
      data-code-exec-card
      data-code-exec-status={isCancelled ? 'cancelled' : rawStatus}
    >
      <div className="inline-flex max-w-full min-w-0 flex-wrap items-center gap-1.5">
        <button
          type="button"
          disabled={!hasDetails}
          onClick={() => setOpen(!open)}
          aria-expanded={hasDetails ? open : undefined}
          data-chat-disclosure={hasDetails || undefined}
          className="inline-flex min-w-0 items-center gap-1.5 rounded-md text-left text-[15px] leading-6 transition-colors enabled:hover:text-neutral-700 disabled:cursor-default"
        >
          <CodeExecHeaderIcon status={rawStatus} cancelled={isCancelled} />
          <span className="min-w-0 truncate">
            <span className={`font-medium text-neutral-700${rawStatus === 'running' ? ' chat-motion-tool-shimmer' : ''}`}>
              Run code
            </span>
            {view.description && (
              <span className="ms-1.5 text-neutral-400 dark:text-neutral-500">
                {' '}{view.description}
              </span>
            )}
          </span>
          {statsLabel && (
            <span
              className="shrink-0 font-mono text-[11px] tabular-nums text-muted-foreground"
              title={statsTitle}
            >
              {statsLabel}
            </span>
          )}
          {isCancelled && (
            <span
              data-code-exec-badge="cancelled"
              className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[11px] font-normal leading-4 text-muted-foreground"
            >
              {t.toolCardCancelled}
            </span>
          )}
          {view.steerInterrupted && (
            <span
              data-code-exec-badge="steer"
              className="shrink-0 rounded bg-warning-soft px-1.5 py-0.5 text-[11px] font-normal leading-4 text-warning"
            >
              {t.toolCardCodeExecSteered}
            </span>
          )}
          {hasDetails && (
            <ChevronDown
              aria-hidden="true"
              size={12}
              className={`shrink-0 text-neutral-400 transition-transform ${open ? 'rotate-180' : ''}`}
            />
          )}
        </button>
      </div>

      {hasDetails && (
        <ChatDisclosureBody open={open}>
          {() => (
            <div className="mt-1.5 ml-1.5 space-y-2 border-l border-border pl-2.5">
              {statusNote && (
                <div className={`text-[11px] whitespace-pre-wrap break-words ${view.steerInterrupted ? 'text-warning' : 'text-muted-foreground'}`}>
                  {statusNote}
                </div>
              )}

              {view.subCalls.length > 0 && (
                <div>
                  <div className="mb-1 flex items-center gap-2 text-[11px] font-medium text-muted-foreground">
                    <span>{t.toolCardCodeExecSubCalls}</span>
                    {view.subCallsTruncated && view.stats && view.stats.totalCalls > view.subCalls.length && (
                      <span className="font-normal tabular-nums text-faint">
                        {fill(t.toolCardCodeExecSubCallsTruncated, {
                          shown: view.subCalls.length,
                          total: view.stats.totalCalls,
                        })}
                      </span>
                    )}
                  </div>
                  <ol
                    className="custom-scrollbar max-h-48 space-y-0.5 overflow-y-auto font-mono text-[11px]"
                    data-code-exec-timeline
                  >
                    {view.subCalls.map((sub) => {
                      const state = subCallStatusSymbol(sub.status)
                      const detail = sub.error || sub.summary || ''
                      return (
                        <li
                          key={`${sub.seq}-${sub.tool}`}
                          className="flex min-w-0 items-baseline gap-1.5 leading-4"
                        >
                          <span className="w-5 shrink-0 text-right tabular-nums text-faint">
                            #{sub.seq}
                          </span>
                          <span className={`shrink-0 ${state.tone}`} aria-hidden="true">
                            {state.glyph}
                          </span>
                          <span className="shrink-0 font-medium text-foreground">
                            {subCallLabel(sub)}
                          </span>
                          <span className={`shrink-0 text-[10px] ${state.tone}`}>
                            {state.label}
                          </span>
                          {sub.durationMs > 0 && (
                            <span className="shrink-0 tabular-nums text-faint">
                              {formatWorkDuration(sub.durationMs, 'en')}
                            </span>
                          )}
                          {detail && (
                            <span
                              className={`min-w-0 flex-1 truncate ${sub.error ? 'text-danger' : 'text-muted-foreground'}`}
                              title={detail}
                            >
                              {detail}
                            </span>
                          )}
                        </li>
                      )
                    })}
                  </ol>
                </div>
              )}

              {modifiedFiles.length > 0 && (
                <div className="space-y-0.5">
                  <div className="text-[11px] font-medium text-muted-foreground">
                    {t.toolCardCodeExecModifiedFiles}
                  </div>
                  <div className="flex flex-wrap gap-1.5 font-mono text-[11px] text-muted-foreground">
                    {modifiedFiles.map((file) => (
                      <span
                        key={file}
                        className="max-w-full truncate rounded bg-muted px-1.5 py-0.5"
                        title={cleanPath(file)}
                      >
                        {cleanPath(file)}
                      </span>
                    ))}
                  </div>
                </div>
              )}

              {view.code && (
                <CollapsibleCodeSection
                  label={t.toolCardCodeExecScript}
                  meta={lineCountLabel(t, view.code)}
                  open={codeOpen}
                  onToggle={() => setCodeOpen((prev) => !prev)}
                >
                  <pre
                    tabIndex={0}
                    className="custom-scrollbar max-h-56 overflow-auto rounded-md bg-muted px-2 py-1.5 font-mono text-[11px] leading-[1.55] whitespace-pre text-foreground/85"
                  >
                    {view.code}
                  </pre>
                </CollapsibleCodeSection>
              )}

              {hasOutput && (
                <CollapsibleCodeSection
                  label={t.toolCardCodeExecOutput}
                  meta={view.outputText ? lineCountLabel(t, view.outputText) : undefined}
                  open={effectiveOutputOpen}
                  onToggle={() => setOutputOpen(!effectiveOutputOpen)}
                >
                  {deferred ? (
                    <div className="whitespace-pre-wrap break-words text-muted-foreground">
                      <HistoricalToolResult key={JSON.stringify(deferred)} reference={deferred} />
                    </div>
                  ) : (
                    <pre
                      tabIndex={0}
                      className="custom-scrollbar max-h-56 overflow-auto rounded-md bg-muted px-2 py-1.5 font-mono text-[11px] leading-[1.55] whitespace-pre-wrap break-words text-foreground/85"
                    >
                      {view.outputText}
                    </pre>
                  )}
                </CollapsibleCodeSection>
              )}

              {sources}

              {errorText && (
                <div className="whitespace-pre-wrap break-words text-danger">
                  {errorText}
                </div>
              )}
            </div>
          )}
        </ChatDisclosureBody>
      )}
    </div>
  )
}
