import { useEffect, useMemo, useState, useSyncExternalStore } from 'react'
import {
  AlertCircle,
  ArrowRightLeft,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  GitBranch,
  Globe,
  Hourglass,
  Loader2,
  PauseCircle,
  Play,
  Reply,
  RotateCw,
  Square,
  Terminal,
  X,
} from 'lucide-react'
import type { BotGroupTurn, BotSummary } from '../../../api/botContracts'
import {
  environmentReadScope,
  environmentView,
  subscribeEnvironmentView,
  subscribeReadScope,
} from '../../../api/environmentView'
import { isRemoteWebSession } from '../../../api/remoteBridge'
import { api } from '../../../api/tauri'
import { Button, IconButton } from '../../../components/Button'
import { notifyError } from '../../../components/appNoticeStore'
import { resolveSignedEnvironmentAssetUrl } from '../../../environment-runtime/public/index'
import { copyToClipboard } from '../../../utils/clipboard'
import { htmlRenderReferenceFromToolCall, isPresentationToolCall } from '../../artifactPresentation'
import { ChatMarkdown } from '../../ChatMarkdown'
import { HtmlFrame, TimelineHtmlPage } from '../../markdown/HtmlFrame'
import { MarkdownStreamingContext } from '../../markdown/markdownStreaming'
import { ToolCallBlock } from '../../ToolCallBlock'
import { ToolCallErrorBoundary } from '../../ToolCallErrorBoundary'
import type { AgentRuntimeConfig, ToolCallRecord } from '../../types'
import { BotAvatar } from '../BotAvatar'
import { botErrorMessage, resolveBotInkColor } from '../botsStore'
import {
  formatBotRuntimeBadge,
  type BotGroupSeatLiveProjection,
  type SettledGroupTurnDetails,
} from './useBotGroupSeatLive'

type GroupHtmlRenderRef = NonNullable<ReturnType<typeof htmlRenderReferenceFromToolCall>>

function formatDuration(ms?: number | null): string | null {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms <= 0) return null
  if (ms < 1000) return `${Math.round(ms)}ms`
  return `${(ms / 1000).toFixed(1)}s`
}

function GroupTurnHtmlPageFrame({
  conversationId,
  reference,
  zh,
  onSendPrompt,
}: {
  conversationId: string
  reference: GroupHtmlRenderRef
  zh: boolean
  onSendPrompt?: (prompt: string) => void
}) {
  const remoteWeb = isRemoteWebSession()
  const env = useSyncExternalStore(subscribeEnvironmentView, environmentView, environmentView)
  const canOpenLocalBrowser = env.primaryLocal && !remoteWeb
  const [src, setSrc] = useState<string | null>(() =>
    api.htmlRenderUrl ? api.htmlRenderUrl(conversationId, reference.attachmentId) : null,
  )
  useEffect(() => {
    if (src !== '') return
    let active = true
    void resolveSignedEnvironmentAssetUrl(`render/${conversationId}/${reference.attachmentId}`, {
      protocol: 'kivio-preview',
    })
      .then((url) => {
        if (active) setSrc(url || null)
      })
      .catch(() => {
        if (active) setSrc(null)
      })
    return () => {
      active = false
    }
  }, [conversationId, reference.attachmentId, src])

  if (src === '') {
    return <div aria-busy="true" style={{ height: reference.height }} />
  }
  if (!src) {
    return (
      <div role="status" className="my-2 text-[12.5px] text-[var(--text-muted)]">
        {zh ? '页面预览暂不可用' : 'Page preview unavailable'}
      </div>
    )
  }
  const handleOpenInBrowser = canOpenLocalBrowser
    ? (themeCss: string) =>
        void api.openHtmlRender(conversationId, reference.attachmentId, themeCss).catch((err) => {
          notifyError(botErrorMessage(err))
        })
    : remoteWeb
      ? () => {
          window.open(src, '_blank', 'noopener,noreferrer')
        }
      : undefined
  return (
    <TimelineHtmlPage key={src} sizeKey={src} initialHeight={reference.height}>
      <HtmlFrame
        published
        src={src}
        title={reference.title}
        initialHeight={reference.height}
        onSendPrompt={onSendPrompt}
        onOpenInBrowser={handleOpenInBrowser}
        fallback={
          <div role="status" className="my-2 text-[12.5px] text-[var(--text-muted)]">
            {zh ? '页面预览暂不可用' : 'Page preview unavailable'}
          </div>
        }
      />
    </TimelineHtmlPage>
  )
}

function GroupTurnHtmlPage(props: {
  conversationId: string
  reference: GroupHtmlRenderRef
  zh: boolean
  onSendPrompt?: (prompt: string) => void
}) {
  const scope = useSyncExternalStore(subscribeReadScope, environmentReadScope)
  return <GroupTurnHtmlPageFrame key={scope} {...props} />
}

export interface ReassignCandidate {
  botId: string
  name: string
  bot?: BotSummary
}

export function BotGroupTurnRow({
  turn,
  bot,
  reassignedFromBot,
  defaultAgentRuntime,
  reassignCandidates,
  live,
  settled,
  zh,
  actionBusy = false,
  onStopTurn,
  onRetryTurn,
  onReassignTurn,
  onResumePausedBot,
  onQuoteReply,
  onForkToThread,
  onOpenBotHome,
  onOpenSubagent,
  onSendHtmlPrompt,
}: {
  turn: BotGroupTurn
  bot?: BotSummary
  reassignedFromBot?: BotSummary
  defaultAgentRuntime: AgentRuntimeConfig
  reassignCandidates: readonly ReassignCandidate[]
  live?: BotGroupSeatLiveProjection
  settled?: SettledGroupTurnDetails
  zh: boolean
  actionBusy?: boolean
  onStopTurn: (botId: string) => void
  onRetryTurn?: (operationId: string) => void
  onReassignTurn?: (operationId: string, newBotId: string) => void
  onResumePausedBot?: (botId: string) => void
  onQuoteReply: (turn: BotGroupTurn, excerpt: string) => void
  onForkToThread?: () => void
  onOpenBotHome?: (bot: BotSummary) => void
  onOpenSubagent?: (subagentConversationId: string) => void
  onSendHtmlPrompt?: (botName: string, prompt: string) => void
}) {
  const [traceExpanded, setTraceExpanded] = useState(false)
  const [copied, setCopied] = useState(false)
  const [reassignMenuOpen, setReassignMenuOpen] = useState(false)
  const [dismissedCard, setDismissedCard] = useState(false)

  useEffect(() => {
    if (!reassignMenuOpen) return
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopPropagation()
        setReassignMenuOpen(false)
      }
    }
    window.addEventListener('keydown', onKeyDown, true)
    return () => window.removeEventListener('keydown', onKeyDown, true)
  }, [reassignMenuOpen])

  const avatar = bot?.avatar ?? turn.avatar
  const color = bot?.color ?? turn.color ?? undefined
  const mascotId = avatar.kind === 'mascot' ? avatar.id : null
  const inkColor = resolveBotInkColor(color, mascotId)

  const isRunning = turn.status === 'running'
  const isPending = turn.status === 'pending'
  const isWaitingPaused = turn.status === 'waiting_paused'
  const isWaitingPeer = turn.status === 'waiting_peer'
  const isFailed = turn.status === 'failed'
  const isStopped = turn.status === 'stopped'
  const isActive = isRunning || isPending || isWaitingPaused || isWaitingPeer
  const activeLive = isRunning && live?.running ? live : undefined

  const settledContent = useMemo(() => {
    const rep = turn.reply?.trim() ?? ''
    const ans = turn.peerAnswer?.trim() ?? ''
    if (rep && ans && !rep.includes(ans)) return `${rep}\n\n${ans}`
    return rep || ans
  }, [turn.peerAnswer, turn.reply])

  const displayContent = activeLive && activeLive.text ? activeLive.text : settledContent
  const displayReasoning = isRunning
    ? (activeLive?.reasoning ?? '')
    : (settled?.reasoning || live?.reasoning || '')

  const allToolRecords = useMemo<ToolCallRecord[]>(() => {
    if (isRunning && activeLive?.tools.length) {
      return activeLive.tools as unknown as ToolCallRecord[]
    }
    if (settled?.toolCalls.length) {
      return settled.toolCalls
    }
    return (live?.tools ?? []) as unknown as ToolCallRecord[]
  }, [activeLive?.tools, isRunning, live?.tools, settled?.toolCalls])

  const htmlRenderRefs = useMemo(() => {
    const refs: GroupHtmlRenderRef[] = []
    const seen = new Set<string>()
    for (const tc of allToolRecords) {
      const ref = htmlRenderReferenceFromToolCall(tc)
      if (ref && !seen.has(ref.attachmentId)) {
        seen.add(ref.attachmentId)
        refs.push(ref)
      }
    }
    return refs
  }, [allToolRecords])

  const traceTools = useMemo(
    () => allToolRecords.filter((tc) => !isPresentationToolCall(tc) || !htmlRenderReferenceFromToolCall(tc)),
    [allToolRecords],
  )

  const subagentIds = turn.subagentIds ?? []
  const hasTrace = displayReasoning.trim().length > 0 || traceTools.length > 0 || subagentIds.length > 0
  const durationLabel = formatDuration(turn.durationMs)
  const runtimeBadge = turn.remoteEnvironmentLabel
    ? turn.remoteEnvironmentLabel
    : formatBotRuntimeBadge(bot, defaultAgentRuntime, zh)

  const otherReassignCandidates = useMemo(
    () => reassignCandidates.filter((c) => c.botId !== turn.botId),
    [reassignCandidates, turn.botId],
  )

  if (turn.status === 'revoked') return null
  if (
    turn.status === 'completed'
    && turn.quiet
    && !displayContent.trim()
    && htmlRenderRefs.length === 0
  ) {
    return null
  }

  const handleCopy = () => {
    if (!displayContent.trim()) return
    void copyToClipboard(displayContent)
    setCopied(true)
    window.setTimeout(() => setCopied(false), 1400)
  }

  const buildExcerpt = () => {
    const clean = displayContent.replace(/\s+/g, ' ').trim()
    if (!clean) return ''
    return [...clean].length > 140 ? `${[...clean].slice(0, 140).join('')}…` : clean
  }

  return (
    <article
      className="kv-group-bot-turn"
      style={{ ['--bot-ink' as string]: inkColor }}
    >
      {/* Left Avatar Column */}
      <button
        type="button"
        disabled={!bot || !onOpenBotHome}
        onClick={() => bot && onOpenBotHome?.(bot)}
        title={
          bot && onOpenBotHome
            ? (zh ? `打开 ${turn.botName} 的主对话` : `Open ${turn.botName}`)
            : turn.botName
        }
        className={`kv-group-bot-avatar-slot ${isRunning ? 'is-running' : ''} disabled:cursor-default`}
      >
        <BotAvatar
          avatar={avatar}
          color={color}
          size={28}
          paused={bot?.paused}
          roundedFull
        />
      </button>

      {/* Right Content Column */}
      <div className="min-w-0 flex-1">
        {/* Author Header & Hover Actions */}
        <div className="flex min-h-[24px] items-center justify-between gap-2">
          <div className="flex min-w-0 flex-wrap items-center gap-1.5">
            <span className="truncate text-[13.5px] font-semibold text-[var(--text)]">
              {turn.botName}
            </span>

            {/* Speaking Bot Runtime / Model or Remote Device Micro-Badge */}
            <span className="inline-flex max-w-[140px] shrink-0 items-center gap-1 truncate rounded bg-[color-mix(in_srgb,var(--text)_5.5%,transparent)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--text-muted)]">
              {turn.remoteEnvironmentId && <Globe size={10} className="shrink-0 text-[var(--accent)]" />}
              <span className="truncate">{runtimeBadge}</span>
            </span>

            {turn.remoteState && (
              <span
                className={`rounded px-1.5 py-0.5 text-[10px] font-medium ${
                  turn.remoteState === 'failed'
                    ? 'bg-danger-soft text-danger'
                    : turn.remoteState === 'unknown'
                      ? 'bg-warning/15 text-warning'
                      : 'bg-[color-mix(in_srgb,var(--accent)_10%,transparent)] text-[var(--accent)]'
                }`}
              >
                {turn.remoteState === 'sending'
                  ? (zh ? '远端投递中' : 'Sending')
                  : turn.remoteState === 'sent'
                    ? (zh ? '已送达远端' : 'Sent')
                    : turn.remoteState === 'failed'
                      ? (zh ? '远端投递失败' : 'Remote failed')
                      : (zh ? '远端状态待确认' : 'Unknown')}
              </span>
            )}

            {reassignedFromBot && (
              <span className="text-[11px] text-[var(--text-muted)]">
                {zh ? `改派自 @${reassignedFromBot.name}` : `Reassigned from @${reassignedFromBot.name}`}
              </span>
            )}

            {typeof turn.retryCount === 'number' && turn.retryCount > 0 && (
              <span className="text-[11px] text-[var(--text-faint,var(--text-muted))]">
                {zh ? `第 ${turn.retryCount} 次重试` : `Retry #${turn.retryCount}`}
              </span>
            )}

            {isRunning && (
              <span className="inline-flex items-center gap-1.5 text-[12px] font-medium text-[var(--accent,#1d6bf0)]">
                <Loader2 size={11.5} className="animate-spin" />
                <span className="truncate">
                  {activeLive?.activeToolName
                    ? activeLive.activeToolName
                    : activeLive?.statusNote
                      ? activeLive.statusNote
                      : (zh ? '正在思考…' : 'Thinking…')}
                </span>
              </span>
            )}
            {isPending && (
              <span className="text-[12px] text-[var(--text-muted)]">
                {zh ? '等待响应…' : 'Starting…'}
              </span>
            )}
            {isWaitingPeer && (
              <span className="inline-flex items-center gap-1 rounded-full bg-[color-mix(in_srgb,var(--accent)_11%,transparent)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)]">
                <Hourglass size={10.5} />
                {zh
                  ? `等待队友子任务回传${turn.waitingForOperationIds?.length ? ` (${turn.waitingForOperationIds.length})` : ''}`
                  : `Waiting for peer${turn.waitingForOperationIds?.length ? ` (${turn.waitingForOperationIds.length})` : ''}`}
              </span>
            )}
            {isWaitingPaused && (
              <span className="inline-flex items-center gap-1 rounded-full bg-warning/15 px-2 py-0.5 text-[11px] text-warning">
                <PauseCircle size={11} />
                {zh ? '已暂停，恢复后自动投递' : 'Paused'}
              </span>
            )}
            {isStopped && (
              <span className="rounded-full bg-[color-mix(in_srgb,var(--text)_7%,transparent)] px-2 py-0.5 text-[11px] text-[var(--text-muted)]">
                {zh ? '已停止' : 'Stopped'}
              </span>
            )}
            {isFailed && (
              <span className="inline-flex items-center gap-1 text-[12px] text-danger">
                <AlertCircle size={12} />
                {zh ? '执行异常' : 'Failed'}
              </span>
            )}
            {turn.status === 'completed' && durationLabel && (
              <span className="text-[11.5px] tabular-nums text-[var(--text-faint,var(--text-muted))]">
                {durationLabel}
              </span>
            )}
          </div>

          {/* Hover-revealed clean icon actions (or always visible Stop while active) */}
          <div
            className={`kv-group-turn-actions flex shrink-0 items-center gap-0.5 ${
              isActive ? 'is-active' : ''
            }`}
          >
            {isActive ? (
              <IconButton
                size="xs"
                label={zh ? `停止 ${turn.botName}` : `Stop ${turn.botName}`}
                onClick={() => onStopTurn(turn.botId)}
              >
                <Square size={11.5} />
              </IconButton>
            ) : (
              <>
                {displayContent.trim().length > 0 && (
                  <IconButton
                    size="xs"
                    label={zh ? '复制回复' : 'Copy reply'}
                    onClick={handleCopy}
                  >
                    {copied ? <Check size={12.5} /> : <Copy size={12.5} />}
                  </IconButton>
                )}
                <IconButton
                  size="xs"
                  label={zh ? `引用并追问 @${turn.botName}` : `Quote & reply to @${turn.botName}`}
                  onClick={() => onQuoteReply(turn, buildExcerpt())}
                >
                  <Reply size={13} />
                </IconButton>
                {onForkToThread && (
                  <IconButton
                    size="xs"
                    label={zh ? '从此条开新子话题' : 'Fork to sub-thread'}
                    onClick={onForkToThread}
                  >
                    <GitBranch size={12.5} />
                  </IconButton>
                )}
              </>
            )}
          </div>
        </div>

        {/* Collapsible Thinking + Tool Steps + Subagents Trace */}
        {hasTrace && (
          <div className="mt-1">
            <button
              type="button"
              onClick={() => setTraceExpanded((v) => !v)}
              className="kv-group-trace-toggle"
            >
              {traceExpanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
              <Terminal size={11.5} />
              <span>
                {[
                  displayReasoning.trim() ? (zh ? '思考过程' : 'Reasoning') : null,
                  traceTools.length > 0
                    ? (zh
                        ? `${traceTools.length} 项工具调用`
                        : `${traceTools.length} tool call${traceTools.length > 1 ? 's' : ''}`)
                    : null,
                  subagentIds.length > 0
                    ? (zh
                        ? `${subagentIds.length} 个子代理`
                        : `${subagentIds.length} subagent${subagentIds.length > 1 ? 's' : ''}`)
                    : null,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </span>
            </button>
            {traceExpanded && (
              <div className="mt-1.5 space-y-2 rounded-xl bg-[color-mix(in_srgb,var(--text)_3.5%,transparent)] px-3.5 py-2.5 text-[12px] text-[var(--text-muted)]">
                {displayReasoning.trim().length > 0 && (
                  <MarkdownStreamingContext.Provider value={isRunning}>
                    <ChatMarkdown
                      content={displayReasoning}
                      conversationId={turn.conversationId}
                      variant="reasoning"
                    />
                  </MarkdownStreamingContext.Provider>
                )}
                {traceTools.length > 0 && (
                  <div className="space-y-1.5">
                    {traceTools.map((tool, index) => (
                      <ToolCallErrorBoundary key={tool.id || `${tool.name}-${index}`}>
                        <ToolCallBlock toolCall={tool} conversationId={turn.conversationId} />
                      </ToolCallErrorBoundary>
                    ))}
                  </div>
                )}
                {subagentIds.length > 0 && (
                  <div className="space-y-1 border-t border-[var(--divider)] pt-2">
                    <div className="text-[11px] font-medium text-[var(--text-muted)]">
                      {zh ? '关联子代理会话' : 'Subagent Sessions'}
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {subagentIds.map((subId, idx) => (
                        <button
                          key={subId}
                          type="button"
                          onClick={() => onOpenSubagent?.(subId)}
                          className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--text)] transition-colors hover:bg-[var(--theme-surface-hover)]"
                        >
                          <Bot size={12} className="text-[var(--accent)]" />
                          <span>{zh ? `子代理 #${idx + 1}` : `Subagent #${idx + 1}`}</span>
                          <span className="font-mono text-[10.5px] text-[var(--text-muted)]">
                            {subId.slice(0, 14)}
                          </span>
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}
          </div>
        )}

        {/* Inline Published HTML Render Views from Seat Session */}
        {htmlRenderRefs.length > 0 && (
          <div className="mt-1.5 space-y-2">
            {htmlRenderRefs.map((ref) => (
              <GroupTurnHtmlPage
                key={`${turn.conversationId}:${ref.attachmentId}`}
                conversationId={turn.conversationId}
                reference={ref}
                zh={zh}
                onSendPrompt={
                  onSendHtmlPrompt
                    ? (prompt) => onSendHtmlPrompt(turn.botName, prompt)
                    : undefined
                }
              />
            ))}
          </div>
        )}

        {/* Borderless Conversational Markdown Body */}
        {displayContent.trim().length > 0 && (
          <div className="mt-1 text-[14px] leading-[1.68] text-[var(--text)]">
            <MarkdownStreamingContext.Provider value={isRunning}>
              <ChatMarkdown content={displayContent} conversationId={turn.conversationId} />
            </MarkdownStreamingContext.Provider>
          </div>
        )}

        {/* Actionable Status Cards for Failed / Stopped / WaitingPaused / WaitingPeer */}
        {!dismissedCard && (isFailed || isStopped || isWaitingPaused) && (
          <div
            data-group-turn-status-card={turn.status}
            className={`mt-2 rounded-xl border px-3.5 py-2.5 text-[12.5px] ${
              isFailed
                ? 'border-danger/25 bg-danger-soft text-danger'
                : isWaitingPaused
                  ? 'border-warning/30 bg-warning/10 text-[var(--text)]'
                  : 'border-[var(--divider)] bg-[color-mix(in_srgb,var(--text)_3%,var(--theme-surface))] text-[var(--text-muted)]'
            }`}
          >
            <div className="flex flex-col gap-2">
              <div
                className="min-w-0 break-words leading-relaxed"
                title={isFailed && turn.errorCode ? `${zh ? '错误码' : 'Error code'}: ${turn.errorCode}` : undefined}
              >
                {isFailed ? (
                  <span>
                    {turn.error || (zh ? '本回合执行失败，可原地重试或改派其他成员接手。' : 'Turn failed. Retry or reassign to another member.')}
                  </span>
                ) : isWaitingPaused ? (
                  <span>
                    {zh
                      ? `${turn.botName} 当前处于暂停状态，恢复运行后自动投递，或直接改派给其他成员。`
                      : `${turn.botName} is paused. Resume to continue or reassign to another member.`}
                  </span>
                ) : (
                  <span>
                    {displayContent.trim()
                      ? (zh ? '回答已中途停止，可重新生成或改派给其他成员。' : 'Turn was stopped. Retry or reassign.')
                      : (zh ? '在回复前已停止' : 'Stopped before replying')}
                  </span>
                )}
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-1.5">
                  {isWaitingPaused && onResumePausedBot && (
                    <Button
                      size="sm"
                      variant="default"
                      disabled={actionBusy}
                      onClick={() => onResumePausedBot(turn.botId)}
                    >
                      <Play size={12} />
                      {zh ? '恢复运行' : 'Resume'}
                    </Button>
                  )}

                  {(isFailed || isStopped) && onRetryTurn && (
                    <Button
                      size="sm"
                      variant="default"
                      disabled={actionBusy}
                      onClick={() => onRetryTurn(turn.operationId)}
                    >
                      <RotateCw size={12} />
                      {zh ? '重试' : 'Retry'}
                    </Button>
                  )}

                  {onReassignTurn && otherReassignCandidates.length > 0 && (
                    <div className="relative">
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={actionBusy}
                        aria-haspopup="menu"
                        aria-expanded={reassignMenuOpen}
                        onClick={() => setReassignMenuOpen((v) => !v)}
                      >
                        <ArrowRightLeft size={12} />
                        {zh ? '改派其他成员' : 'Reassign'}
                        <ChevronDown size={11.5} />
                      </Button>
                      {reassignMenuOpen && (
                        <>
                          <div
                            className="fixed inset-0 z-30"
                            onClick={() => setReassignMenuOpen(false)}
                            aria-hidden="true"
                          />
                          <div
                            role="menu"
                            className="kv-menu chat-motion-popover absolute bottom-full left-0 z-40 mb-1.5 min-w-[220px] max-w-[280px]"
                          >
                            <div className="px-2.5 py-1 text-[11px] font-medium text-[var(--text-muted)]">
                              {zh ? '选择接手成员' : 'Reassign task to'}
                            </div>
                            {otherReassignCandidates.map((cand) => (
                              <button
                                key={cand.botId}
                                type="button"
                                role="menuitem"
                                onClick={() => {
                                  setReassignMenuOpen(false)
                                  onReassignTurn(turn.operationId, cand.botId)
                                }}
                                className="kv-menu-item flex w-full items-start gap-2 text-left"
                              >
                                {cand.bot && (
                                  <span className="mt-0.5 shrink-0">
                                    <BotAvatar
                                      avatar={cand.bot.avatar}
                                      color={cand.bot.color}
                                      size={18}
                                      roundedFull
                                    />
                                  </span>
                                )}
                                <span className="min-w-0 flex-1">
                                  <span className="block truncate font-medium text-[var(--text)]">
                                    {cand.name}
                                  </span>
                                  {cand.bot?.soulSummary && (
                                    <span className="block truncate text-[11px] font-normal text-[var(--text-muted)]">
                                      {cand.bot.soulSummary}
                                    </span>
                                  )}
                                </span>
                              </button>
                            ))}
                          </div>
                        </>
                      )}
                    </div>
                  )}
                </div>

                <IconButton
                  size="xs"
                  variant="ghost"
                  label={
                    isWaitingPaused
                      ? (zh ? '取消等待投递' : 'Cancel queued turn')
                      : isFailed
                        ? (zh ? '收起异常提示' : 'Dismiss error card')
                        : (zh ? '收起已停止提示' : 'Dismiss stopped notice')
                  }
                  onClick={() => {
                    if (isWaitingPaused) onStopTurn(turn.botId)
                    else setDismissedCard(true)
                  }}
                >
                  <X size={12} />
                </IconButton>
              </div>
            </div>
          </div>
        )}
      </div>
    </article>
  )
}
