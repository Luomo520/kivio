import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type KeyboardEvent,
  type ReactNode,
} from 'react'
import { createPortal } from 'react-dom'
import { open as openDialog } from '../../../api/environmentDialog'
import {
  Archive,
  ArchiveRestore,
  ArrowUp,
  ArrowUpRight,
  AtSign,
  CalendarClock,
  Check,
  ChevronDown,
  CornerDownRight,
  FolderOpen,
  GitBranch,
  Loader2,
  MessageSquarePlus,
  MessagesSquare,
  Paperclip,
  Pencil,
  Play,
  Quote,
  RotateCw,
  Square,
  Trash2,
  Users,
  Workflow,
  X,
} from 'lucide-react'
import type {
  BotGroupMessage,
  BotGroupQuote,
  BotGroupReplyMode,
  BotGroupRoom,
  BotGroupTaskWait,
  BotGroupTurn,
  BotSummary,
} from '../../../api/botContracts'
import { isRemoteWebSession } from '../../../api/remoteBridge'
import { api, isTauriRuntime } from '../../../api/tauri'
import { Button, IconButton } from '../../../components/Button'
import { notifyError } from '../../../components/appNoticeStore'
import { confirmDialog } from '../../../components/dialogQueue'
import type { Lang } from '../../../components/i18n'
import { ChatAttachments } from '../../ChatAttachments'
import { ChatTitlebarActions } from '../../ChatTitlebarActions'
import { botGroupHash, getRouteBotGroup, setHash } from '../../chatRoutes'
import {
  draftKey,
  getComposerDraft,
  setComposerDraft,
  subscribeComposerDraft,
} from '../../composerDraft'
import { PendingInteractionSlot } from '../../PendingInteractionSlot'
import {
  chatTitlebarMacInsetClass,
  chatTitlebarPillButtonClass,
  chatTitlebarRowClass,
  usesNativeTitlebar,
} from '../../platform'
import type { ConversationSelectionScope } from '../../Sidebar'
import { SidebarToggleIcon } from '../../SidebarToggleIcon'
import type {
  AgentRuntimeConfig,
  ConversationListItem,
  ConversationSearchHit,
  PendingAttachment,
} from '../../types'
import { BotAvatar } from '../BotAvatar'
import {
  botErrorMessage,
  getBotsSnapshotSync,
  isPendingBotsSnapshot,
  refreshBotsSnapshot,
  setBotsSnapshotLocal,
  useBotsSnapshot,
} from '../botsStore'
import { BotGroupAvatarStack } from './BotGroupAvatar'
import { BotGroupModal } from './BotGroupModal'
import { BotGroupSidePanel } from './BotGroupSidePanel'
import { BotGroupTurnRow } from './BotGroupTurnRow'
import { GroupTaskWaitsBar } from './GroupTaskWaitsBar'
import {
  applyMentionInsertion,
  computeGroupDraftAudience,
  detectActiveMentionQuery,
  isBareMentionOnlyDraft,
  parseGroupThreadCommand,
  prefixDraftWithMention,
  scanGroupMentions,
  type GroupDraftAudience,
  type GroupMemberOption,
} from './groupMentions'
import { formatBotRuntimeBadge, useBotGroupSeatLive } from './useBotGroupSeatLive'
import './botGroupRoom.css'

const PAGE_SIZE = 40
const IMAGE_EXTENSIONS = new Set(['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'tiff', 'tif', 'heic', 'heif'])

function formatTime(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return ''
  try {
    const d = new Date(ms * (ms < 1e12 ? 1000 : 1))
    return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
  } catch {
    return ''
  }
}

function generateGroupMessageId(): string {
  const rand =
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID().replace(/-/g, '')
      : `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 10)}`
  return `bgm_${rand}`
}

function fileToBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(new Error('Failed to read file'))
    reader.onload = () => {
      const result = typeof reader.result === 'string' ? reader.result : ''
      const idx = result.indexOf(',')
      resolve(idx >= 0 ? result.slice(idx + 1) : result)
    }
    reader.readAsDataURL(file)
  })
}

function renderUserTextWithMentions(
  text: string,
  members: readonly GroupMemberOption[],
  botById: ReadonlyMap<string, BotSummary>,
): ReactNode {
  if (!text.includes('@') && !text.includes('＠')) return text
  const spans = scanGroupMentions(text, members).filter(
    (s) => s.kind === 'member' || s.kind === 'everyone',
  )
  if (spans.length === 0) return text

  const parts: ReactNode[] = []
  let cursor = 0
  for (const span of spans) {
    if (span.start < cursor || span.end > text.length) continue
    if (span.start > cursor) parts.push(text.slice(cursor, span.start))
    const bot = span.kind === 'member' && span.botId ? botById.get(span.botId) : undefined
    const rawMention = text.slice(span.start, span.end)
    parts.push(
      <span key={`m-${span.start}`} className="kv-group-inline-mention">
        {bot && <BotAvatar avatar={bot.avatar} color={bot.color} size={13} roundedFull />}
        <span>{rawMention}</span>
      </span>,
    )
    cursor = span.end
  }
  if (cursor < text.length) parts.push(text.slice(cursor))
  return parts.length > 0 ? parts : text
}

function GroupAudiencePill({
  replyMode,
  audience,
  members,
  botById,
  defaultAgentRuntime,
  zh,
  onSelectMode,
}: {
  replyMode: BotGroupReplyMode
  audience: GroupDraftAudience
  members: readonly GroupMemberOption[]
  botById: ReadonlyMap<string, BotSummary>
  defaultAgentRuntime: AgentRuntimeConfig
  zh: boolean
  onSelectMode: (mode: BotGroupReplyMode) => void
}) {
  const [open, setOpen] = useState(false)
  useEffect(() => {
    if (!open) return
    const onKeyDown = (e: globalThis.KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopPropagation()
        setOpen(false)
      }
    }
    window.addEventListener('keydown', onKeyDown, true)
    return () => window.removeEventListener('keydown', onKeyDown, true)
  }, [open])
  const nameById = useMemo(() => new Map(members.map((m) => [m.botId, m.name])), [members])
  const targetNames = audience.botIds
    .map((id) => nameById.get(id))
    .filter((n): n is string => Boolean(n))

  const singleBot = audience.botIds.length === 1 ? botById.get(audience.botIds[0]) : undefined
  const singleRuntimeBadge = singleBot
    ? formatBotRuntimeBadge(singleBot, defaultAgentRuntime, zh)
    : null

  const label = useMemo(() => {
    if (audience.isCompact) {
      return targetNames.length === members.length
        ? (zh ? '将压缩全员上下文' : 'Compact all')
        : (zh ? `将压缩：${targetNames.map((n) => `@${n}`).join('、')}` : `Compact: ${targetNames.join(', ')}`)
    }
    if (audience.explicitMention) {
      if (targetNames.length === members.length && members.length > 1) {
        return zh ? `本条将唤醒：全部 ${members.length} 人` : `Wakes all ${members.length}`
      }
      return zh
        ? `本条将唤醒：${targetNames.map((n) => `@${n}`).join('、')}`
        : `Wakes: ${targetNames.map((n) => `@${n}`).join(', ')}`
    }
    if (replyMode.kind === 'bot') {
      const leadName = nameById.get(replyMode.botId)
      if (leadName) {
        return zh ? `未@时：由 @${leadName} 负责` : `Default: @${leadName} leads`
      }
    }
    if (replyMode.kind === 'all') {
      return zh ? `未@时：全员 (${members.length}) 并行回复` : `Default: all ${members.length} reply`
    }
    return zh ? '未@时：仅记录备注' : 'Default: mentions only'
  }, [audience.explicitMention, audience.isCompact, members.length, nameById, replyMode, targetNames, zh])

  return (
    <div className="relative flex min-w-0 items-center gap-1.5">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={zh ? '默认回复规则' : 'Default reply rule'}
        className="kv-group-reply-pill"
      >
        <span className="truncate font-medium text-[var(--text)]">{label}</span>
        <ChevronDown
          size={12}
          className={`shrink-0 transition-transform duration-[var(--kv-dur-fast)] ${open ? 'rotate-180' : ''}`}
        />
      </button>
      {singleRuntimeBadge && !audience.isCompact && (
        <span className="hidden shrink-0 items-center gap-1 rounded bg-[color-mix(in_srgb,var(--text)_5%,transparent)] px-1.5 py-0.5 text-[10.5px] text-[var(--text-muted)] sm:inline-flex">
          {singleRuntimeBadge}
          {singleBot?.paused && (
            <span className="text-warning">· {zh ? '已暂停' : 'Paused'}</span>
          )}
        </span>
      )}

      {open && (
        <>
          <div className="fixed inset-0 z-30" onClick={() => setOpen(false)} aria-hidden="true" />
          <div
            role="menu"
            className="kv-menu chat-motion-popover absolute bottom-full left-0 z-40 mb-2 w-64"
          >
            <div className="px-2.5 py-1.5 text-[11px] font-medium text-[var(--text-muted)]">
              {zh ? '未显式 @ 点名时默认谁回复' : 'Who replies when no @mention is used'}
            </div>
            <button
              type="button"
              role="menuitemradio"
              aria-checked={replyMode.kind === 'all'}
              onClick={() => {
                onSelectMode({ kind: 'all' })
                setOpen(false)
              }}
              className="kv-menu-item flex w-full items-center gap-2.5"
            >
              <Users size={15} className="shrink-0 text-[var(--text-muted)]" />
              <span className="min-w-0 flex-1 truncate">
                {zh ? '全部成员并行回复' : 'All members reply'}
              </span>
              {replyMode.kind === 'all' && <Check size={13.5} className="shrink-0" />}
            </button>
            <button
              type="button"
              role="menuitemradio"
              aria-checked={replyMode.kind === 'mentions'}
              onClick={() => {
                onSelectMode({ kind: 'mentions' })
                setOpen(false)
              }}
              className="kv-menu-item flex w-full items-center gap-2.5"
            >
              <AtSign size={15} className="shrink-0 text-[var(--text-muted)]" />
              <span className="min-w-0 flex-1 truncate">
                {zh ? '仅在 @点名时回复' : 'Only when @mentioned'}
              </span>
              {replyMode.kind === 'mentions' && <Check size={13.5} className="shrink-0" />}
            </button>
            {members.length > 0 && (
              <div className="my-1 border-t border-[var(--theme-surface-border)]" />
            )}
            {members.map((m) => {
              const b = botById.get(m.botId)
              const checked = replyMode.kind === 'bot' && replyMode.botId === m.botId
              return (
                <button
                  key={m.botId}
                  type="button"
                  role="menuitemradio"
                  aria-checked={checked}
                  onClick={() => {
                    onSelectMode({ kind: 'bot', botId: m.botId })
                    setOpen(false)
                  }}
                  className="kv-menu-item flex w-full items-center gap-2.5"
                >
                  {b ? (
                    <BotAvatar avatar={b.avatar} color={b.color} size={18} roundedFull />
                  ) : (
                    <Users size={14} />
                  )}
                  <span className="min-w-0 flex-1 truncate">
                    {zh ? `@${m.name} 主理` : `@${m.name} leads`}
                  </span>
                  {checked && <Check size={13.5} className="shrink-0" />}
                </button>
              )
            })}
          </div>
        </>
      )}
    </div>
  )
}

export interface BotGroupRoomViewProps {
  lang: Lang
  sidebarCollapsed: boolean
  onExpandSidebar: () => void
  onNewConversation: () => void
  onSelectConversation: (
    id: string,
    conversation?: ConversationListItem | ConversationSearchHit,
    scope?: ConversationSelectionScope,
  ) => void
  titlebarHost?: HTMLDivElement | null
  dockToolbarHost?: HTMLDivElement | null
  inspectorOpen?: boolean
  inspectorWidth?: number
  onToggleInspector?: () => void
  onInspectorWidthChange?: (width: number) => void
  onCloseInspector?: () => void
}

export function BotGroupRoomView({
  lang,
  sidebarCollapsed,
  onExpandSidebar,
  onNewConversation,
  onSelectConversation,
  titlebarHost = null,
  dockToolbarHost = null,
  inspectorOpen: inspectorOpenProp,
  inspectorWidth: inspectorWidthProp,
  onToggleInspector: onToggleInspectorProp,
  onInspectorWidthChange: onInspectorWidthChangeProp,
  onCloseInspector: onCloseInspectorProp,
}: BotGroupRoomViewProps) {
  const zh = lang === 'zh'
  const botsSnapshot = useBotsSnapshot()
  const { bots, groupRooms = [] } = botsSnapshot
  const snapshotReady = !isPendingBotsSnapshot(botsSnapshot)
  const botById = useMemo(() => new Map(bots.map((b) => [b.id, b])), [bots])

  // Support both controlled (from Chat.tsx) and uncontrolled (standalone tests) inspector state
  const [localInspectorOpen, setLocalInspectorOpen] = useState(false)
  const [localInspectorWidth, setLocalInspectorWidth] = useState(360)
  const inspectorOpen = inspectorOpenProp ?? localInspectorOpen
  const inspectorWidth = inspectorWidthProp ?? localInspectorWidth
  const toggleInspector = useCallback(() => {
    if (onToggleInspectorProp) onToggleInspectorProp()
    else setLocalInspectorOpen((v) => !v)
  }, [onToggleInspectorProp])
  const closeInspector = useCallback(() => {
    if (onCloseInspectorProp) onCloseInspectorProp()
    else setLocalInspectorOpen(false)
  }, [onCloseInspectorProp])
  const setInspectorWidth = useCallback(
    (w: number) => {
      if (onInspectorWidthChangeProp) onInspectorWidthChangeProp(w)
      else setLocalInspectorWidth(w)
    },
    [onInspectorWidthChangeProp],
  )

  const [route, setRoute] = useState(() => getRouteBotGroup())
  useEffect(() => {
    const syncRoute = () => setRoute(getRouteBotGroup())
    window.addEventListener('hashchange', syncRoute)
    return () => window.removeEventListener('hashchange', syncRoute)
  }, [])

  const routeGroupId = route?.groupId ?? null
  const groupId = routeGroupId ?? groupRooms.find((r) => !r.archived)?.id ?? groupRooms[0]?.id ?? ''
  const threadId = route?.threadId ?? null

  const snapshotRoom = useMemo(
    () => groupRooms.find((r) => r.id === groupId) ?? null,
    [groupId, groupRooms],
  )
  const [pageRoom, setPageRoom] = useState<BotGroupRoom | null>(null)
  const isDeletedActiveRoute = Boolean(routeGroupId && snapshotReady && !snapshotRoom)

  useEffect(() => {
    if (!isDeletedActiveRoute) return
    setPageRoom(null)
    setMessages([])
    setHash('#chat')
  }, [isDeletedActiveRoute])

  const room = useMemo(() => {
    if (isDeletedActiveRoute) return null
    const matchingPage = pageRoom?.id === groupId ? pageRoom : null
    if (matchingPage && snapshotRoom) {
      return snapshotRoom.revision > matchingPage.revision ? snapshotRoom : matchingPage
    }
    return matchingPage ?? snapshotRoom
  }, [groupId, isDeletedActiveRoute, pageRoom, snapshotRoom])

  const [messages, setMessages] = useState<BotGroupMessage[]>([])
  const [pageTaskWaits, setPageTaskWaits] = useState<BotGroupTaskWait[]>([])
  const [hasEarlier, setHasEarlier] = useState(false)
  const [loading, setLoading] = useState(false)
  const [loadingEarlier, setLoadingEarlier] = useState(false)
  const [sending, setSending] = useState(false)
  const [continuingId, setContinuingId] = useState<string | null>(null)
  const [turnActionOpId, setTurnActionOpId] = useState<string | null>(null)
  const [createOpen, setCreateOpen] = useState(false)
  const [threadMenuOpen, setThreadMenuOpen] = useState(false)
  useEffect(() => {
    if (!threadMenuOpen) return
    const onKeyDown = (e: globalThis.KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopPropagation()
        setThreadMenuOpen(false)
      }
    }
    window.addEventListener('keydown', onKeyDown, true)
    return () => window.removeEventListener('keydown', onKeyDown, true)
  }, [threadMenuOpen])
  const [renamingThreadId, setRenamingThreadId] = useState<string | null>(null)
  const [threadRenameDraft, setThreadRenameDraft] = useState('')
  const threadRenameInputRef = useRef<HTMLInputElement>(null)

  // Composer state (persisted per group / per thread via composerDraft.ts)
  const groupDraftKey = useMemo(
    () => (groupId ? draftKey(threadId ? `bot-group:${groupId}:${threadId}` : `bot-group:${groupId}`) : null),
    [groupId, threadId],
  )
  const [draft, setDraftState] = useState(() =>
    groupDraftKey ? (getComposerDraft(groupDraftKey)?.input ?? '') : '',
  )
  const [pendingAttachments, setPendingAttachments] = useState<PendingAttachment[]>([])
  const [replyQuote, setReplyQuote] = useState<BotGroupQuote | null>(null)
  const [dragActive, setDragActive] = useState(false)
  const [caretPos, setCaretPos] = useState(0)
  const [mentionIndex, setMentionIndex] = useState(0)
  const [slashIndex, setSlashIndex] = useState(0)
  const textareaRef = useRef<HTMLTextAreaElement>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)
  const scrollerRef = useRef<HTMLDivElement>(null)
  const stickToBottomRef = useRef(true)

  useEffect(() => {
    const restored = groupDraftKey ? (getComposerDraft(groupDraftKey)?.input ?? '') : ''
    setDraftState(restored)
    setCaretPos(restored.length)
    setPendingAttachments([])
    setReplyQuote(null)
  }, [groupDraftKey])

  useEffect(() => {
    if (!groupDraftKey) return
    return subscribeComposerDraft((key, nextDraft) => {
      if (key !== groupDraftKey) return
      setDraftState((prev) => (prev === nextDraft.input ? prev : nextDraft.input))
    })
  }, [groupDraftKey])

  const setDraft = useCallback(
    (nextOrUpdater: string | ((prev: string) => string)) => {
      setDraftState((prev) => {
        const next = typeof nextOrUpdater === 'function' ? nextOrUpdater(prev) : nextOrUpdater
        if (groupDraftKey) {
          setComposerDraft(groupDraftKey, { input: next, quotes: [], attachments: [] })
        }
        return next
      })
    },
    [groupDraftKey],
  )

  // Auto-resize composer textarea height smoothly
  useLayoutEffect(() => {
    const el = textareaRef.current
    if (!el) return
    el.style.height = '0px'
    el.style.height = `${Math.min(176, Math.max(26, el.scrollHeight))}px`
  }, [draft])

  const pageReqSeqRef = useRef(0)
  const lastMarkedReadRef = useRef<{ groupId: string; seq: number }>({ groupId: '', seq: 0 })

  const loadLatestPage = useCallback(
    async (silent = false) => {
      if (!groupId || !isTauriRuntime()) return
      const reqSeq = ++pageReqSeqRef.current
      if (!silent) setLoading(true)
      try {
        const res = await api.botGroupRoomPage({
          groupId,
          threadId,
          limit: PAGE_SIZE,
        })
        if (reqSeq !== pageReqSeqRef.current) return
        setPageRoom(res.room)
        setMessages(res.messages)
        setHasEarlier(res.hasEarlier)
        setPageTaskWaits(res.taskWaits ?? [])

        const latestSeq = Math.max(
          res.room.latestSequence ?? 0,
          res.messages.length > 0 ? res.messages[res.messages.length - 1].sequence : 0,
        )
        const alreadyRead = res.room.lastReadSequence ?? 0
        if (
          latestSeq > alreadyRead
          && typeof api.botGroupRoomMarkRead === 'function'
          && (lastMarkedReadRef.current.groupId !== res.room.id || lastMarkedReadRef.current.seq < latestSeq)
        ) {
          lastMarkedReadRef.current = { groupId: res.room.id, seq: latestSeq }
          void api
            .botGroupRoomMarkRead(res.room.id, latestSeq)
            .then((updated) => {
              if (!updated?.id) return
              setPageRoom((prev) => (prev && prev.id === updated.id ? updated : prev))
              const currentSnap = getBotsSnapshotSync()
              const existingRooms = currentSnap.groupRooms ?? []
              if (existingRooms.some((r) => r.id === updated.id)) {
                setBotsSnapshotLocal({
                  bots: currentSnap.bots,
                  groupRooms: existingRooms.map((r) => (r.id === updated.id ? updated : r)),
                })
              }
            })
            .catch(() => {})
        }
      } catch (err) {
        if (reqSeq !== pageReqSeqRef.current) return
        if (!silent) notifyError(botErrorMessage(err))
      } finally {
        if (!silent && reqSeq === pageReqSeqRef.current) setLoading(false)
      }
    },
    [groupId, threadId],
  )

  useEffect(() => {
    stickToBottomRef.current = true
    void loadLatestPage(false)
    return () => {
      pageReqSeqRef.current += 1
    }
  }, [loadLatestPage])

  useEffect(() => {
    if (!groupId || !isTauriRuntime()) return
    let disposed = false
    let unsub: (() => void) | undefined
    void api
      .onBotGroupRoomChanged((changedGroupId) => {
        if (!disposed && changedGroupId === groupId) {
          void loadLatestPage(true)
        }
      })
      .then((fn) => {
        if (disposed) fn()
        else unsub = fn
      })
      .catch(() => {})
    return () => {
      disposed = true
      unsub?.()
    }
  }, [groupId, loadLatestPage])

  const loadEarlier = async () => {
    if (!groupId || loadingEarlier || !hasEarlier || messages.length === 0) return
    const earliestSeq = messages[0].sequence
    const scroller = scrollerRef.current
    const prevScrollHeight = scroller?.scrollHeight ?? 0
    setLoadingEarlier(true)
    try {
      const res = await api.botGroupRoomPage({
        groupId,
        threadId,
        beforeSequence: earliestSeq,
        limit: PAGE_SIZE,
      })
      setPageRoom(res.room)
      setHasEarlier(res.hasEarlier)
      setPageTaskWaits(res.taskWaits ?? [])
      setMessages((prev) => {
        const existing = new Set(prev.map((m) => m.id))
        const older = res.messages.filter((m) => !existing.has(m.id))
        return [...older, ...prev]
      })
      requestAnimationFrame(() => {
        if (scroller) {
          scroller.scrollTop += scroller.scrollHeight - prevScrollHeight
        }
      })
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setLoadingEarlier(false)
    }
  }

  const activeSeats = useMemo(() => {
    if (!room) return []
    if (!threadId) return room.members
    const thread = room.threads.find((t) => t.id === threadId)
    return thread?.members ?? room.members
  }, [room, threadId])

  const memberBots = useMemo(
    () =>
      (room?.members ?? [])
        .map((m) => botById.get(m.botId))
        .filter((b): b is BotSummary => Boolean(b)),
    [botById, room?.members],
  )

  const memberOptions = useMemo<GroupMemberOption[]>(
    () => [
      ...(room?.members ?? []).map((m) => {
        const b = botById.get(m.botId)
        return {
          botId: m.botId,
          name: b?.name ?? m.botId,
          slug: b?.slug ?? null,
        }
      }),
      ...(room?.remoteMembers ?? []).map((rm) => ({
        botId: rm.memberKey,
        name: rm.botName,
        slug: null,
      })),
    ],
    [botById, room?.members, room?.remoteMembers],
  )

  const reassignCandidates = useMemo(
    () =>
      (room?.members ?? []).map((m) => {
        const b = botById.get(m.botId)
        return {
          botId: m.botId,
          name: b?.name ?? m.botId,
          bot: b,
        }
      }),
    [botById, room?.members],
  )

  const {
    liveByConversationId,
    settledDetailsByOperationId,
    defaultAgentRuntime,
    waitingSeats,
    selectedWaitingSeat,
    setSelectedWaitingConversationId,
    interactionSnapshot,
    resolveToolConfirm,
    resolveSessionConsent,
    dismissUserPrompt,
    persistApprovedSandbox,
  } = useBotGroupSeatLive(activeSeats, botById, messages)

  const waitingConversationIds = useMemo(
    () => new Set(waitingSeats.map((s) => s.conversationId)),
    [waitingSeats],
  )

  // Combine backend taskWaits with any active local waitingSeats (avoiding duplicates)
  const combinedTaskWaits = useMemo<BotGroupTaskWait[]>(() => {
    const out = [...pageTaskWaits]
    const seenConv = new Set(out.map((w) => `${w.conversationId}:${w.reason}`))
    for (const ws of waitingSeats) {
      const key = `${ws.conversationId}:waiting_approval`
      if (seenConv.has(key)) continue
      seenConv.add(key)
      out.push({
        operationId: `approval:${ws.conversationId}`,
        botId: ws.botId,
        botName: ws.botName,
        conversationId: ws.conversationId,
        reason: 'waiting_approval',
        detail: null,
      })
    }
    return out
  }, [pageTaskWaits, waitingSeats])

  const handleScroll = () => {
    const el = scrollerRef.current
    if (!el) return
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight
    stickToBottomRef.current = dist < 72
  }

  useLayoutEffect(() => {
    const el = scrollerRef.current
    if (el && stickToBottomRef.current) {
      el.scrollTop = el.scrollHeight
    }
  }, [messages, liveByConversationId])

  const activeTurnCount = useMemo(() => {
    let count = 0
    for (const m of messages) {
      for (const t of m.turns) {
        if (
          t.status === 'running'
          || t.status === 'pending'
          || t.status === 'waiting_paused'
          || t.status === 'waiting_peer'
        ) {
          count += 1
        }
      }
    }
    return count
  }, [messages])
  const hasActiveTurns = activeTurnCount > 0

  // @Mention & Folder Path autocomplete
  const activeMention = useMemo(() => detectActiveMentionQuery(draft, caretPos), [caretPos, draft])

  const mentionCandidates = useMemo(() => {
    if (!activeMention || !room) return []
    const q = activeMention.query.trim().toLowerCase()
    const list: Array<
      | { kind: 'everyone'; key: string; label: string; insertName: string; desc: string }
      | { kind: 'bot'; key: string; bot: BotSummary | undefined; name: string; desc: string }
      | { kind: 'folder'; key: string; path: string; name: string }
    > = []
    for (const opt of memberOptions) {
      if (
        !q
        || opt.name.toLowerCase().includes(q)
        || (opt.slug ?? '').toLowerCase().includes(q)
      ) {
        const bot = botById.get(opt.botId)
        list.push({
          kind: 'bot',
          key: opt.botId,
          bot,
          name: opt.name,
          desc: bot?.soulSummary || (opt.slug ? `@${opt.slug}` : ''),
        })
      }
    }
    const everyoneName = zh ? '全体成员' : 'everyone'
    if (!q || 'everyone'.includes(q) || '全体成员'.includes(q) || '所有人'.includes(q)) {
      list.push({
        kind: 'everyone',
        key: '__everyone__',
        label: `@${everyoneName}`,
        insertName: everyoneName,
        desc: zh ? '唤醒群内全部成员并行回复' : 'Wake all members in parallel',
      })
    }
    // Authorized folder hints when room has folders
    for (const folder of room.folders ?? []) {
      const normalized = folder.replace(/\\/g, '/')
      const leaf = normalized.split('/').filter(Boolean).pop() || folder
      if (!q || leaf.toLowerCase().includes(q) || normalized.toLowerCase().includes(q)) {
        list.push({
          kind: 'folder',
          key: `folder:${folder}`,
          path: folder,
          name: leaf,
        })
      }
    }
    return list
  }, [activeMention, botById, memberOptions, room, zh])

  // Slash commands autocomplete (`/compact`, `/thread`)
  const activeSlashQuery = useMemo(() => {
    const trimmedStart = draft.trimStart()
    if (!trimmedStart.startsWith('/')) return null
    const spaceIdx = trimmedStart.search(/\s/)
    if (spaceIdx >= 0) return null
    return trimmedStart.slice(1).toLowerCase()
  }, [draft])

  const slashCandidates = useMemo(() => {
    if (activeSlashQuery === null) return []
    const all = [
      {
        cmd: '/compact',
        label: '/compact',
        desc: zh ? '压缩群成员席位上下文（可附带保留重点）' : 'Compact member seat contexts',
      },
      {
        cmd: '/thread',
        label: '/thread',
        desc: zh ? '基于当前群聊新开独立子话题（可附带标题）' : 'Create a new sub-thread with optional title',
      },
    ]
    return all.filter((item) => item.cmd.slice(1).includes(activeSlashQuery))
  }, [activeSlashQuery, zh])

  useEffect(() => {
    setMentionIndex(0)
  }, [activeMention?.query])

  useEffect(() => {
    setSlashIndex(0)
  }, [activeSlashQuery])

  const insertMentionCandidate = (insertName: string, isPath = false) => {
    if (!activeMention) return
    const res = isPath
      ? {
          text: `${draft.slice(0, activeMention.start)}@${insertName} ${draft.slice(activeMention.end)}`,
          caret: activeMention.start + insertName.length + 2,
        }
      : applyMentionInsertion(draft, activeMention, insertName)
    setDraft(res.text)
    setCaretPos(res.caret)
    requestAnimationFrame(() => {
      const el = textareaRef.current
      if (el) {
        el.focus()
        el.setSelectionRange(res.caret, res.caret)
      }
    })
  }

  const insertSlashCommand = (cmd: string) => {
    const next = `${cmd} `
    setDraft(next)
    setCaretPos(next.length)
    requestAnimationFrame(() => {
      const el = textareaRef.current
      if (el) {
        el.focus()
        el.setSelectionRange(next.length, next.length)
      }
    })
  }

  const handleMentionReply = useCallback(
    (botName: string) => {
      setDraft((prev) => {
        const next = prefixDraftWithMention(prev, botName)
        requestAnimationFrame(() => {
          const el = textareaRef.current
          if (el) {
            el.focus()
            el.setSelectionRange(next.length, next.length)
            setCaretPos(next.length)
          }
        })
        return next
      })
    },
    [setDraft],
  )

  const handleQuoteReply = useCallback(
    (turn: BotGroupTurn, excerpt: string) => {
      setReplyQuote({
        messageId: turn.messageId,
        authorName: turn.botName,
        botId: turn.botId,
        excerpt: excerpt || turn.botName,
      })
      handleMentionReply(turn.botName)
    },
    [handleMentionReply],
  )

  const handleSendHtmlPrompt = useCallback(
    (botName: string, prompt: string) => {
      const trimmed = prompt.trim()
      if (!trimmed) return
      const next = prefixDraftWithMention(trimmed, botName)
      setDraft(next)
      setCaretPos(next.length)
      requestAnimationFrame(() => {
        const el = textareaRef.current
        if (el) {
          el.focus()
          el.setSelectionRange(next.length, next.length)
        }
      })
    },
    [setDraft],
  )

  const openBotHome = useCallback(
    async (bot: BotSummary) => {
      try {
        if (bot.homeConversationId) {
          onSelectConversation(bot.homeConversationId, undefined, { project: null, set: null })
          return
        }
        const { conversation } = await api.botsOpenHomeChat(bot.id)
        onSelectConversation(conversation.id, undefined, { project: null, set: null })
      } catch (err) {
        notifyError(botErrorMessage(err))
      }
    },
    [onSelectConversation],
  )

  const handleJumpToMessage = useCallback((messageId: string) => {
    const el = scrollerRef.current?.querySelector(`[data-group-msg-id="${CSS.escape(messageId)}"]`)
    if (el && 'scrollIntoView' in el) {
      el.scrollIntoView({ behavior: 'smooth', block: 'center' })
    }
  }, [])

  // Attachment picking, paste & drag-drop
  const appendAttachmentsFromPaths = useCallback(async (paths: string[]) => {
    const clean = paths.map((p) => p.trim()).filter(Boolean)
    if (clean.length === 0) return
    try {
      if (typeof api.chatInspectAttachmentPaths === 'function') {
        const inspected = await api.chatInspectAttachmentPaths(clean)
        const next: PendingAttachment[] = inspected
          .filter((item) => item.type === 'image' || item.type === 'file')
          .map((item) => ({
            id: `att-${crypto.randomUUID()}`,
            type: item.type === 'image' ? 'image' : 'file',
            name: item.name || item.path.split(/[\\/]/).pop() || 'file',
            path: item.path,
            sizeBytes: item.sizeBytes,
          }))
        if (next.length > 0) {
          setPendingAttachments((prev) => [...prev, ...next])
          return
        }
      }
    } catch {
      // Fall back to extension classification below
    }
    const fallback: PendingAttachment[] = clean.map((p) => {
      const name = p.replace(/\\/g, '/').split('/').pop() || 'file'
      const ext = name.split('.').pop()?.toLowerCase() ?? ''
      return {
        id: `att-${crypto.randomUUID()}`,
        type: IMAGE_EXTENSIONS.has(ext) ? 'image' : 'file',
        name,
        path: p,
      }
    })
    setPendingAttachments((prev) => [...prev, ...fallback])
  }, [])

  const appendAttachmentsFromFiles = useCallback(async (files: File[]) => {
    if (files.length === 0) return
    const added: PendingAttachment[] = []
    for (const [idx, file] of files.entries()) {
      const ext = file.name.split('.').pop()?.toLowerCase() ?? ''
      const isImg = file.type.startsWith('image/') || IMAGE_EXTENSIONS.has(ext)
      const dataBase64 = await fileToBase64(file)
      if (isImg) {
        const name = file.name || `pasted-image-${Date.now()}-${idx + 1}.png`
        const res = await api.chatSavePastedImage(name, file.type || 'image/png', dataBase64)
        if (!res.success || !res.path || !res.name) {
          throw new Error(res.error || (zh ? '保存图片失败' : 'Failed to save image'))
        }
        added.push({
          id: `att-${crypto.randomUUID()}`,
          type: 'image',
          name: res.name,
          path: res.path,
          sizeBytes: file.size,
        })
      } else if (file.size > 0) {
        const name = file.name || `pasted-file-${Date.now()}-${idx + 1}`
        const res = await api.chatSavePastedAttachment(name, dataBase64)
        if (!res.success || !res.path || !res.name) {
          throw new Error(res.error || (zh ? '保存附件失败' : 'Failed to save attachment'))
        }
        added.push({
          id: `att-${crypto.randomUUID()}`,
          type: 'file',
          name: res.name,
          path: res.path,
          sizeBytes: file.size,
        })
      }
    }
    if (added.length > 0) {
      setPendingAttachments((prev) => [...prev, ...added])
    }
  }, [zh])

  const handlePickAttachments = async () => {
    if (isRemoteWebSession()) {
      fileInputRef.current?.click()
      return
    }
    try {
      const selected = await openDialog({
        multiple: true,
        title: zh ? '选择图片或文件附件' : 'Select images or files',
      })
      const paths = Array.isArray(selected) ? selected : selected ? [selected] : []
      await appendAttachmentsFromPaths(paths)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleComposerPaste = async (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    const files = Array.from(e.clipboardData.files ?? []).filter((f) => f.size > 0 || f.name)
    if (files.length === 0) return
    e.preventDefault()
    try {
      await appendAttachmentsFromFiles(files)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleComposerDrop = async (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault()
    setDragActive(false)
    const files = Array.from(e.dataTransfer.files ?? []).filter((f) => f.size > 0 || f.name)
    if (files.length === 0) return
    try {
      await appendAttachmentsFromFiles(files)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const audience = useMemo(
    () => computeGroupDraftAudience(draft, memberOptions, room?.replyMode ?? { kind: 'all' }),
    [draft, memberOptions, room?.replyMode],
  )

  const bareMentionBlocked = useMemo(
    () => pendingAttachments.length === 0 && isBareMentionOnlyDraft(draft, memberOptions),
    [draft, memberOptions, pendingAttachments.length],
  )

  const handleCreateThread = async (title?: string | null) => {
    if (!room) return
    try {
      const res = await api.botGroupThreadCreate(room.id, title ?? null)
      setPageRoom(res.room)
      void refreshBotsSnapshot()
      setHash(botGroupHash(room.id, res.thread.id))
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleForkThreadFromMessage = async (sourceMessageId: string) => {
    if (!room) return
    try {
      const res = await api.botGroupThreadFork(room.id, sourceMessageId)
      setPageRoom(res.room)
      void refreshBotsSnapshot()
      setHash(botGroupHash(room.id, res.thread.id))
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleSend = async () => {
    if (!room || sending) return
    const text = draft.trim()
    if (!text && pendingAttachments.length === 0) return
    if (bareMentionBlocked) return

    // Handle `/thread <optional title>` slash command
    const threadCmd = parseGroupThreadCommand(text)
    if (threadCmd.isThread) {
      setDraft('')
      setCaretPos(0)
      await handleCreateThread(threadCmd.title)
      return
    }

    setSending(true)
    const messageId = generateGroupMessageId()
    const attachmentPaths = pendingAttachments.map((a) => a.path)
    try {
      const created = await api.botGroupRoomSend({
        groupId: room.id,
        threadId,
        revision: room.revision,
        messageId,
        text,
        ...(attachmentPaths.length > 0 ? { attachmentPaths } : {}),
        ...(replyQuote ? { quote: replyQuote } : {}),
      })
      setDraft('')
      setCaretPos(0)
      setPendingAttachments([])
      setReplyQuote(null)
      stickToBottomRef.current = true
      setMessages((prev) => (prev.some((m) => m.id === created.id) ? prev : [...prev, created]))
      void loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
      void loadLatestPage(true)
    } finally {
      setSending(false)
    }
  }

  const handleTextareaKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return

    if (activeMention && mentionCandidates.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault()
        setMentionIndex((i) => (i + 1) % mentionCandidates.length)
        return
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault()
        setMentionIndex((i) => (i - 1 + mentionCandidates.length) % mentionCandidates.length)
        return
      }
      if (e.key === 'Enter' || e.key === 'Tab') {
        e.preventDefault()
        const picked = mentionCandidates[mentionIndex] ?? mentionCandidates[0]
        if (picked) {
          if (picked.kind === 'folder') insertMentionCandidate(picked.path, true)
          else insertMentionCandidate(picked.kind === 'everyone' ? picked.insertName : picked.name)
        }
        return
      }
      if (e.key === 'Escape') {
        e.preventDefault()
        setCaretPos(-1)
        return
      }
    }

    if (slashCandidates.length > 0 && !activeMention) {
      if (e.key === 'ArrowDown') {
        e.preventDefault()
        setSlashIndex((i) => (i + 1) % slashCandidates.length)
        return
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault()
        setSlashIndex((i) => (i - 1 + slashCandidates.length) % slashCandidates.length)
        return
      }
      if (e.key === 'Tab') {
        e.preventDefault()
        const picked = slashCandidates[slashIndex] ?? slashCandidates[0]
        if (picked) insertSlashCommand(picked.cmd)
        return
      }
    }

    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault()
      void handleSend()
    }
  }

  const handleStop = async (targetBotId?: string | null) => {
    if (!room) return
    try {
      const updated = await api.botGroupRoomStop(room.id, threadId, targetBotId ?? null)
      setPageRoom(updated)
      void loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleContinueFuse = async (messageId: string) => {
    if (!room || continuingId) return
    setContinuingId(messageId)
    try {
      await api.botGroupRoomContinue(room.id, messageId)
      await loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setContinuingId(null)
    }
  }

  const handleRetryTurn = async (operationId: string) => {
    if (!room || turnActionOpId) return
    setTurnActionOpId(operationId)
    try {
      const updatedMsg = await api.botGroupRoomRetryTurn(room.id, operationId)
      setMessages((prev) => prev.map((m) => (m.id === updatedMsg.id ? updatedMsg : m)))
      void loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setTurnActionOpId(null)
    }
  }

  const handleReassignTurn = async (operationId: string, newBotId: string) => {
    if (!room || turnActionOpId) return
    setTurnActionOpId(operationId)
    try {
      const updatedMsg = await api.botGroupRoomReassignTurn(room.id, operationId, newBotId)
      setMessages((prev) => prev.map((m) => (m.id === updatedMsg.id ? updatedMsg : m)))
      void loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setTurnActionOpId(null)
    }
  }

  const handleResumePausedBot = async (targetBotId: string) => {
    try {
      await api.botsUpdate(targetBotId, { paused: false })
      await refreshBotsSnapshot()
      void loadLatestPage(true)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleRestoreArchivedRoom = async () => {
    if (!room) return
    try {
      const updated = await api.botGroupRoomArchive(room.id, false)
      setPageRoom(updated)
      const currentSnap = getBotsSnapshotSync()
      const existingRooms = currentSnap.groupRooms ?? []
      if (existingRooms.some((r) => r.id === updated.id)) {
        setBotsSnapshotLocal({
          bots: currentSnap.bots,
          groupRooms: existingRooms.map((r) => (r.id === updated.id ? updated : r)),
        })
      } else {
        void refreshBotsSnapshot()
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleChangeReplyMode = async (nextMode: BotGroupReplyMode) => {
    if (!room) return
    try {
      const updated = await api.botGroupRoomUpdate({
        groupId: room.id,
        revision: room.revision,
        replyMode: nextMode,
      })
      setPageRoom(updated)
      void refreshBotsSnapshot()
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const commitRenameThread = async (targetThreadId: string) => {
    if (!room) return
    const nextTitle = threadRenameDraft.trim()
    setRenamingThreadId(null)
    if (!nextTitle) return
    try {
      const updated = await api.botGroupThreadRename(room.id, targetThreadId, nextTitle)
      setPageRoom(updated)
      void refreshBotsSnapshot()
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleDeleteThread = async (targetThreadId: string, title: string) => {
    if (!room) return
    const ok = await confirmDialog({
      message: zh
        ? `删除群子话题「${title}」？该子话题内的群聊记录将被移除，主房间与其他子话题不受影响。`
        : `Delete thread "${title}"? Messages in this thread will be removed while the main room remains intact.`,
      confirmLabel: zh ? '删除话题' : 'Delete thread',
      danger: true,
    })
    if (!ok) return
    try {
      const updated = await api.botGroupThreadDelete(room.id, targetThreadId)
      setPageRoom(updated)
      void refreshBotsSnapshot()
      if (threadId === targetThreadId) {
        setHash(botGroupHash(room.id, null))
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  useEffect(() => {
    if (renamingThreadId) {
      window.setTimeout(() => {
        threadRenameInputRef.current?.focus()
        threadRenameInputRef.current?.select()
      }, 15)
    }
  }, [renamingThreadId])

  if (!room) {
    return (
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3.5 px-6 text-center">
        <MessagesSquare size={28} className="text-[var(--text-muted)]" strokeWidth={1.65} />
        <h2 className="text-[17px] font-semibold tracking-tight text-[var(--text)]">
          {zh ? '还没有打开的数字员工群聊' : 'No Bot Group Selected'}
        </h2>
        <p className="max-w-sm text-[13px] leading-relaxed text-[var(--text-muted)]">
          {zh
            ? '将多位数字员工拉入同一群聊房间，用 @名称 点名分工、自动接力协作。'
            : 'Bring multiple Bots into one group chat with @mention routing and automatic handoffs.'}
        </p>
        <Button variant="primary" size="sm" onClick={() => setCreateOpen(true)}>
          <Users size={14} />
          {zh ? '新建数字员工群聊' : 'New Bot Group'}
        </Button>
        <BotGroupModal
          open={createOpen}
          lang={lang}
          onClose={() => setCreateOpen(false)}
          onSaved={(created) => {
            setCreateOpen(false)
            setHash(botGroupHash(created.id))
          }}
        />
      </div>
    )
  }

  const activeThreadObj = threadId ? room.threads.find((t) => t.id === threadId) ?? null : null
  const activeThreadLabel = activeThreadObj?.title?.trim() || (zh ? '新话题' : 'Untitled')
  const totalMemberCount = room.members.length + (room.remoteMembers?.length ?? 0)
  const canSend =
    !sending
    && !bareMentionBlocked
    && (draft.trim().length > 0 || pendingAttachments.length > 0)
  const stopOwnsSendSlot = hasActiveTurns && !canSend

  // Single-row topbar controls (portaled into ChatTitlebar on Windows/Linux; inside 52px row on macOS)
  const singleRowTitlebarControls = (
    <div className="flex min-w-0 flex-1 items-center justify-between gap-2 overflow-hidden" data-tauri-drag-region>
      {/* Left: Group Pill + Inline Sub-Thread Breadcrumb Dropdown */}
      <div className="flex min-w-0 flex-1 items-center gap-1 overflow-hidden" data-tauri-drag-region="false">
        <button
          type="button"
          data-group-titlebar-pill
          aria-expanded={inspectorOpen}
          onClick={toggleInspector}
          title={zh ? `${room.name} · 打开或收起群工作台` : `${room.name} · Toggle group inspector`}
          className={`${chatTitlebarPillButtonClass} min-w-0 max-w-[280px] !shrink gap-2 px-2 text-[var(--text)]`}
        >
          <BotGroupAvatarStack members={memberBots} avatarSize={20} maxVisible={4} />
          <span className="min-w-0 truncate text-[14px] font-medium tracking-[-0.01em] text-[var(--text)]">
            {room.name}
          </span>
          <span className="shrink-0 rounded-full bg-[color-mix(in_srgb,var(--text)_7%,transparent)] px-1.5 py-0.5 text-[11px] font-medium tabular-nums text-[var(--text-muted)]">
            {totalMemberCount}
          </span>
          {room.archived && (
            <span className="inline-flex shrink-0 items-center gap-0.5 rounded bg-warning/15 px-1.5 py-0.5 text-[10.5px] font-medium text-warning">
              <Archive size={10} />
              {zh ? '已归档' : 'Archived'}
            </span>
          )}
        </button>

        {/* Inline Single-Row Thread Breadcrumb Dropdown (zero 2nd-row bar!) */}
        {(activeThreadObj || room.threads.length > 0) && (
          <div className="relative flex min-w-0 shrink items-center">
            {activeThreadObj && (
              <span className="mx-0.5 shrink-0 select-none text-[13px] text-[var(--text-faint,var(--text-muted))]">
                /
              </span>
            )}
            {renamingThreadId && activeThreadObj && renamingThreadId === activeThreadObj.id ? (
              <input
                ref={threadRenameInputRef}
                type="text"
                maxLength={60}
                value={threadRenameDraft}
                onChange={(e) => setThreadRenameDraft(e.target.value)}
                onBlur={() => void commitRenameThread(activeThreadObj.id)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault()
                    void commitRenameThread(activeThreadObj.id)
                  } else if (e.key === 'Escape') {
                    e.preventDefault()
                    setRenamingThreadId(null)
                  }
                }}
                className="h-7 w-40 rounded border border-[var(--accent)] bg-transparent px-2 text-[12.5px] font-medium text-[var(--text)] outline-none"
              />
            ) : (
              <button
                type="button"
                data-group-thread-breadcrumb
                aria-haspopup="menu"
                aria-expanded={threadMenuOpen}
                onClick={() => setThreadMenuOpen((v) => !v)}
                className={`${chatTitlebarPillButtonClass} min-w-0 max-w-[180px] !shrink gap-1 px-2 text-[13px] text-[var(--text-muted)] hover:text-[var(--text)]`}
              >
                <span className="min-w-0 truncate font-medium">
                  {activeThreadObj
                    ? activeThreadLabel
                    : (zh ? `话题 (${room.threads.length})` : `Threads (${room.threads.length})`)}
                </span>
                <ChevronDown size={12.5} className="shrink-0" />
              </button>
            )}

            {threadMenuOpen && (
              <>
                <div
                  className="fixed inset-0 z-30"
                  onClick={() => setThreadMenuOpen(false)}
                  aria-hidden="true"
                />
                <div
                  role="menu"
                  className="kv-menu chat-motion-popover absolute left-0 top-full z-40 mt-1.5 w-60"
                >
                  <button
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      setThreadMenuOpen(false)
                      setHash(botGroupHash(room.id, null))
                    }}
                    className="kv-menu-item flex w-full items-center gap-2"
                  >
                    <MessagesSquare size={13.5} className="shrink-0 text-[var(--text-muted)]" />
                    <span className="min-w-0 flex-1 truncate">{zh ? '主对话' : 'Main room'}</span>
                    {!threadId && <Check size={13} className="shrink-0" />}
                  </button>

                  {room.threads.length > 0 && (
                    <div className="my-1 border-t border-[var(--theme-surface-border)]" />
                  )}

                  {room.threads.map((t) => {
                    const active = t.id === threadId
                    const label = t.title?.trim() || (zh ? '新话题' : 'Untitled')
                    return (
                      <div key={t.id} className="flex items-center gap-0.5 pr-1">
                        <button
                          type="button"
                          role="menuitem"
                          onClick={() => {
                            setThreadMenuOpen(false)
                            setHash(botGroupHash(room.id, t.id))
                          }}
                          className="kv-menu-item flex min-w-0 flex-1 items-center gap-2"
                        >
                          <GitBranch size={12.5} className="shrink-0 text-[var(--text-muted)]" />
                          <span className="min-w-0 flex-1 truncate">{label}</span>
                          {active && <Check size={13} className="shrink-0" />}
                        </button>
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? `重命名 ${label}` : `Rename ${label}`}
                          onClick={() => {
                            setThreadMenuOpen(false)
                            setHash(botGroupHash(room.id, t.id))
                            setRenamingThreadId(t.id)
                            setThreadRenameDraft(label)
                          }}
                        >
                          <Pencil size={11.5} />
                        </IconButton>
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? `删除 ${label}` : `Delete ${label}`}
                          onClick={() => {
                            setThreadMenuOpen(false)
                            void handleDeleteThread(t.id, label)
                          }}
                        >
                          <Trash2 size={11.5} />
                        </IconButton>
                      </div>
                    )
                  })}
                </div>
              </>
            )}
          </div>
        )}
      </div>

      {/* Right: Stop All (when active) + New Thread + macOS SidebarToggleIcon */}
      <div className="flex shrink-0 items-center gap-1" data-tauri-drag-region="false">
        {hasActiveTurns && (
          <Button variant="ghost" size="sm" onClick={() => void handleStop(null)}>
            <Square size={11.5} />
            {zh ? '全部停止' : 'Stop All'}
          </Button>
        )}
        <IconButton
          size="sm"
          variant="ghost"
          label={zh ? '新话题' : 'New Thread'}
          title={
            zh
              ? '开辟新子话题（所有成员拥有全新独立上下文）'
              : 'New sub-thread with fresh member contexts'
          }
          onClick={() => void handleCreateThread(null)}
        >
          <MessageSquarePlus size={15.5} strokeWidth={1.8} />
        </IconButton>
        {usesNativeTitlebar && !inspectorOpen && (
          <IconButton
            size="sm"
            variant="ghost"
            label={zh ? '展开群工作台' : 'Open group inspector'}
            aria-expanded={inspectorOpen}
            onClick={toggleInspector}
          >
            <SidebarToggleIcon side="right" open={inspectorOpen} />
          </IconButton>
        )}
      </div>
    </div>
  )

  return (
    <>
      {/* On Windows/Linux (!usesNativeTitlebar), portal into ChatTitlebar and render ZERO <header> in pane body */}
      {!usesNativeTitlebar && titlebarHost && createPortal(singleRowTitlebarControls, titlebarHost)}

      <div
        className={`flex min-h-0 min-w-0 flex-1 flex-col${dragActive ? ' kv-group-drop-active' : ''}`}
        onDragOver={(e) => {
          if (e.dataTransfer.types.includes('Files')) {
            e.preventDefault()
            setDragActive(true)
          }
        }}
        onDragLeave={(e) => {
          if (e.currentTarget === e.target) setDragActive(false)
        }}
        onDrop={(e) => void handleComposerDrop(e)}
      >
        {/* macOS only: standard 52px chat-titlebar-row (never rendered on Windows/Linux) */}
        {usesNativeTitlebar && (
          <div
            className={`chat-titlebar-row ${chatTitlebarRowClass} ${
              sidebarCollapsed ? `${chatTitlebarMacInsetClass} pr-3` : 'px-4'
            } shrink-0 border-b border-transparent`}
            data-tauri-drag-region
          >
            {sidebarCollapsed && (
              <div className="mr-1 shrink-0" data-tauri-drag-region="false">
                <ChatTitlebarActions
                  sidebarExpanded={false}
                  onToggleSidebar={onExpandSidebar}
                  onNewConversation={onNewConversation}
                />
              </div>
            )}
            {singleRowTitlebarControls}
          </div>
        )}

        {/* Pure Conversational Chat Viewport */}
        <div
          ref={scrollerRef}
          onScroll={handleScroll}
          className="custom-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto px-6 py-4"
        >
          <div className="mx-auto flex w-full max-w-3xl flex-1 flex-col">
            {hasEarlier && (
              <div className="mb-4 flex justify-center">
                <Button
                  variant="ghost"
                  size="sm"
                  disabled={loadingEarlier}
                  onClick={() => void loadEarlier()}
                >
                  {loadingEarlier
                    ? (zh ? '加载中…' : 'Loading…')
                    : (zh ? '查看更早的聊天记录' : 'Load earlier messages')}
                </Button>
              </div>
            )}

            {loading && messages.length === 0 ? (
              <div className="my-auto flex items-center justify-center py-16 text-[13px] text-[var(--text-muted)]">
                <Loader2 size={16} className="mr-2 animate-spin" />
                {zh ? '正在打开群聊…' : 'Opening group chat…'}
              </div>
            ) : messages.length === 0 ? (
              <div className="my-auto flex flex-col items-center px-4 py-12 text-center">
                <BotGroupAvatarStack members={memberBots} avatarSize={38} maxVisible={6} />
                <h2 className="mt-4 text-[19px] font-semibold tracking-tight text-[var(--text)]">
                  {activeThreadObj
                    ? (activeThreadObj.title?.trim() || (zh ? '全新的独立子话题已就绪' : 'New Thread'))
                    : room.name}
                </h2>
                {room.instructions?.trim() ? (
                  <p className="mt-1.5 max-w-md text-[13px] leading-relaxed text-[var(--text-muted)]">
                    {room.instructions}
                  </p>
                ) : (
                  <p className="mt-1.5 max-w-md text-[13px] leading-relaxed text-[var(--text-muted)]">
                    {zh
                      ? '直接发话开启讨论，或点击下方 @名称 指定成员。成员之间也可以通过 @点名 自动接力协作。'
                      : 'Start a conversation with this group. Mention specific bots with @Name or @everyone.'}
                  </p>
                )}
                <div className="mt-5 flex max-w-lg flex-wrap items-center justify-center gap-2">
                  {memberOptions.map((m) => {
                    const b = botById.get(m.botId)
                    return (
                      <button
                        key={m.botId}
                        type="button"
                        onClick={() => handleMentionReply(m.name)}
                        className="inline-flex items-center gap-1.5 rounded-full border border-[var(--divider)] bg-[var(--theme-surface)] px-3 py-1.5 text-[12.5px] font-medium text-[var(--text)] shadow-2xs transition-colors hover:bg-[var(--theme-surface-hover)]"
                      >
                        {b && <BotAvatar avatar={b.avatar} color={b.color} size={16} roundedFull />}
                        <span>@{m.name}</span>
                      </button>
                    )
                  })}
                  <button
                    type="button"
                    onClick={() => handleMentionReply(zh ? '全体成员' : 'everyone')}
                    className="inline-flex items-center gap-1.5 rounded-full border border-[var(--divider)] bg-[var(--theme-surface)] px-3 py-1.5 text-[12.5px] font-medium text-[var(--text-muted)] transition-colors hover:bg-[var(--theme-surface-hover)] hover:text-[var(--text)]"
                  >
                    <Users size={13.5} />
                    <span>@{zh ? '全体成员' : 'everyone'}</span>
                  </button>
                </div>
              </div>
            ) : (
              <div className="flex flex-col gap-3.5 pb-3">
                {messages.map((msg) => {
                  const kind = msg.kind
                  const quietTurns = msg.turns.filter((t) => {
                    if (t.status !== 'completed' || !t.quiet) return false
                    const rep = t.reply?.trim() ?? ''
                    const ans = t.peerAnswer?.trim() ?? ''
                    return !rep && !ans
                  })
                  const quietLabel =
                    quietTurns.length > 0
                      ? zh
                        ? `${quietTurns.map((t) => t.botName).join('、')} 已阅 · 无需补充`
                        : `${quietTurns.map((t) => t.botName).join(', ')} read · nothing to add`
                      : null

                  return (
                    <Fragment key={msg.id}>
                      {/* 1. User Message Bubble (with optional Quote & Attachments) */}
                      {kind.type === 'owner_post' && (
                        <div
                          data-group-msg-id={msg.id}
                          className="group/user flex flex-col items-end gap-1.5 pt-2"
                        >
                          {msg.quote && (
                            <button
                              type="button"
                              onClick={() => handleJumpToMessage(msg.quote!.messageId)}
                              className="inline-flex max-w-[min(82%,620px)] items-center gap-1.5 rounded-xl border border-[var(--divider)] bg-[color-mix(in_srgb,var(--text)_3%,var(--theme-surface))] px-3 py-1 text-left text-[12px] text-[var(--text-muted)] hover:text-[var(--text)]"
                            >
                              <Quote size={11.5} className="shrink-0 opacity-70" />
                              <span className="shrink-0 font-medium text-[var(--text)]">
                                @{msg.quote.authorName}
                              </span>
                              <span className="truncate">{msg.quote.excerpt}</span>
                            </button>
                          )}
                          {msg.attachments && msg.attachments.length > 0 && (
                            <ChatAttachments
                              attachments={msg.attachments}
                              variant="user"
                            />
                          )}
                          {msg.text.trim().length > 0 && (
                            <div className="kv-group-user-bubble">
                              {kind.compact_instructions !== undefined && (
                                <span className="mr-1.5 inline-block rounded bg-[color-mix(in_srgb,var(--text)_8%,transparent)] px-1.5 py-0.5 font-mono text-[11px] text-[var(--text-muted)]">
                                  /compact
                                </span>
                              )}
                              {renderUserTextWithMentions(msg.text, memberOptions, botById)}
                            </div>
                          )}
                          <span className="pr-1 text-[11px] tabular-nums text-[var(--text-faint,var(--text-muted))] opacity-0 transition-opacity duration-[var(--kv-dur-fast)] group-hover/user:opacity-100">
                            {formatTime(msg.createdAt)}
                          </span>
                        </div>
                      )}

                      {/* Cross-chat brief / Sub-thread fork anchor / Scheduled / Automation Triggers */}
                      {kind.type === 'cross_chat_brief' && (() => {
                        const isForkAnchor =
                          Boolean(
                            activeThreadObj?.sourceMessageId
                              && kind.source_conversation_id === activeThreadObj.sourceMessageId,
                          )
                          || kind.source_title === '分叉源消息'
                          || kind.source_conversation_id.startsWith('bgm_')
                        if (isForkAnchor) {
                          const cleanedBody = msg.text
                            .replace(/^分叉上下文锚点[：:]\s*\n?(?:原消息[：:]\s*)?/u, '')
                            .replace(/([@＠][^\s\n]+)\s*\n+\s*/gu, '$1 ')
                            .replace(/\n{3,}/g, '\n\n')
                            .trim()
                          return (
                            <div data-group-msg-id={msg.id} className="flex flex-col items-start gap-1.5 pt-2">
                              <div className="inline-flex items-center gap-1.5 text-[11.5px] text-[var(--text-muted)]">
                                <GitBranch size={12} className="shrink-0 text-[var(--accent)]" />
                                <button
                                  type="button"
                                  onClick={() => setHash(botGroupHash(room.id, null))}
                                  className="hover:text-[var(--text)] hover:underline"
                                >
                                  {zh ? '从主群消息分叉' : 'Forked from main room'}
                                </button>
                              </div>
                              {cleanedBody.length > 0 && (
                                <div className="kv-group-fork-card max-w-[min(90%,660px)]">
                                  {renderUserTextWithMentions(cleanedBody, memberOptions, botById)}
                                </div>
                              )}
                            </div>
                          )
                        }
                        return (
                          <div data-group-msg-id={msg.id} className="pt-2">
                            <div className="kv-group-trigger-card">
                              <div className="mb-1 flex flex-wrap items-center gap-1.5 text-[11.5px] font-medium text-[var(--text-muted)]">
                                <MessagesSquare size={12} className="shrink-0 text-[var(--accent)]" />
                                <span>
                                  {zh
                                    ? `转自对话「${kind.source_title || kind.source_conversation_id}」`
                                    : `From chat "${kind.source_title || kind.source_conversation_id}"`}
                                </span>
                                {kind.note && (
                                  <span className="rounded bg-[color-mix(in_srgb,var(--text)_7%,transparent)] px-1.5 py-0.5 text-[10px] font-normal">
                                    {zh ? '简报备注' : 'Note'}
                                  </span>
                                )}
                                <button
                                  type="button"
                                  data-group-cross-chat-jump
                                  onClick={() =>
                                    onSelectConversation(kind.source_conversation_id, undefined, {
                                      project: null,
                                      set: null,
                                    })
                                  }
                                  className="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[11px] font-normal text-[var(--accent)] transition-colors hover:bg-[color-mix(in_srgb,var(--accent)_10%,transparent)]"
                                >
                                  <span>{zh ? '查看原对话' : 'Open source'}</span>
                                  <ArrowUpRight size={11.5} />
                                </button>
                                <span className="ml-auto text-[11px] font-normal tabular-nums text-[var(--text-faint,var(--text-muted))]">
                                  {formatTime(msg.createdAt)}
                                </span>
                              </div>
                              {msg.attachments && msg.attachments.length > 0 && (
                                <div className="mb-1.5">
                                  <ChatAttachments attachments={msg.attachments} variant="assistant" />
                                </div>
                              )}
                              {msg.text.trim().length > 0 && (
                                <div className="text-[13.5px] leading-relaxed text-[var(--text)]">
                                  {renderUserTextWithMentions(msg.text, memberOptions, botById)}
                                </div>
                              )}
                            </div>
                          </div>
                        )
                      })()}

                      {kind.type === 'scheduled_trigger' && (
                        <div data-group-msg-id={msg.id} className="pt-2">
                          <div className="kv-group-trigger-card">
                            <div className="mb-1 flex items-center gap-1.5 text-[11.5px] font-medium text-[var(--text-muted)]">
                              <CalendarClock size={12.5} className="shrink-0 text-[var(--accent)]" />
                              <span>
                                {zh ? `定时任务触发 · ${kind.task_name}` : `Schedule · ${kind.task_name}`}
                              </span>
                              <span className="ml-auto text-[11px] font-normal tabular-nums text-[var(--text-faint,var(--text-muted))]">
                                {formatTime(msg.createdAt)}
                              </span>
                            </div>
                            {msg.text.trim().length > 0 && (
                              <div className="text-[13.5px] leading-relaxed text-[var(--text)]">
                                {renderUserTextWithMentions(msg.text, memberOptions, botById)}
                              </div>
                            )}
                          </div>
                        </div>
                      )}

                      {kind.type === 'automation_trigger' && (
                        <div data-group-msg-id={msg.id} className="pt-2">
                          <div className="kv-group-trigger-card">
                            <div className="mb-1 flex items-center gap-1.5 text-[11.5px] font-medium text-[var(--text-muted)]">
                              <Workflow size={12.5} className="shrink-0 text-[var(--accent)]" />
                              <span>
                                {zh ? `自动化触发 · ${kind.automation_name}` : `Automation · ${kind.automation_name}`}
                              </span>
                              <span className="ml-auto text-[11px] font-normal tabular-nums text-[var(--text-faint,var(--text-muted))]">
                                {formatTime(msg.createdAt)}
                              </span>
                            </div>
                            {msg.text.trim().length > 0 && (
                              <div className="text-[13.5px] leading-relaxed text-[var(--text)]">
                                {renderUserTextWithMentions(msg.text, memberOptions, botById)}
                              </div>
                            )}
                          </div>
                        </div>
                      )}

                      {/* 2. Spine-Aligned Quiet Collaboration Event Lines */}
                      {kind.type === 'mention_handoff' && (
                        <div data-group-msg-id={msg.id} className="kv-group-event-line">
                          <CornerDownRight size={12} className="shrink-0 opacity-70" />
                          <span>
                            {zh
                              ? `@${kind.from_bot_name} 点名交接给 @${kind.to_bot_name}`
                              : `@${kind.from_bot_name} mentioned @${kind.to_bot_name}`}
                          </span>
                        </div>
                      )}

                      {kind.type === 'peer_ask' && (
                        <div data-group-msg-id={msg.id} className="kv-group-event-line">
                          <CornerDownRight size={12} className="shrink-0 opacity-70" />
                          <span>
                            {zh
                              ? `@${kind.from_bot_name} 向 @${kind.to_bot_name} 发起群内协同请求`
                              : `@${kind.from_bot_name} asked @${kind.to_bot_name}`}
                            {kind.subject ? ` · ${kind.subject}` : ''}
                          </span>
                        </div>
                      )}

                      {kind.type === 'peer_reply_wake' && (
                        <div data-group-msg-id={msg.id} className="kv-group-event-line">
                          <CornerDownRight size={12} className="shrink-0 opacity-70" />
                          <span>
                            {zh
                              ? `@${kind.from_bot_name} 已将协同结果回传给 @${kind.to_bot_name}`
                              : `@${kind.from_bot_name} replied to @${kind.to_bot_name}`}
                          </span>
                        </div>
                      )}

                      {kind.type === 'peer_assign_synthesis' && (
                        <div data-group-msg-id={msg.id} className="kv-group-event-line">
                          <CornerDownRight size={12} className="shrink-0 opacity-70" />
                          <span>
                            {zh
                              ? `同群子任务全部结算 (${kind.child_operation_ids.length})，主理人正在汇总结论`
                              : `All ${kind.child_operation_ids.length} peer subtasks settled; lead synthesizing`}
                          </span>
                        </div>
                      )}

                      {/* 3. Compact Inline 6-Hop Safety Fuse Banner */}
                      {kind.type === 'auto_hop_paused' &&
                        (kind.resumed ? (
                          <div data-group-msg-id={msg.id} className="kv-group-event-line">
                            <RotateCw size={11.5} className="shrink-0 opacity-70" />
                            <span>
                              {zh
                                ? `已确认继续协作（连续 ${kind.hop_count} 跳后恢复）`
                                : `Continued collaboration after ${kind.hop_count} automatic handoffs`}
                            </span>
                          </div>
                        ) : (
                          <div data-group-msg-id={msg.id} className="kv-group-fuse-banner my-1 ml-10">
                            <div className="min-w-0 flex-1">
                              <div className="text-[13px] font-medium text-[var(--text)]">
                                {zh
                                  ? `自动协作接力已连续执行 ${kind.hop_count} 跳，已暂停唤醒 ${kind.paused_bot_names.map((n) => `@${n}`).join('、')}`
                                  : `Paused after ${kind.hop_count} automatic handoffs (${kind.paused_bot_names.map((n) => `@${n}`).join(', ')})`}
                              </div>
                              <div className="mt-0.5 text-[11.5px] text-[var(--text-muted)]">
                                {zh
                                  ? '为避免无限往返消耗额度，请确认是否继续接力。'
                                  : 'Confirm to continue another round of collaboration.'}
                              </div>
                            </div>
                            <Button
                              variant="primary"
                              size="sm"
                              disabled={continuingId === msg.id}
                              onClick={() => void handleContinueFuse(msg.id)}
                            >
                              <Play size={12} />
                              {continuingId === msg.id
                                ? (zh ? '唤醒中…' : 'Resuming…')
                                : (zh ? '继续协作' : 'Continue')}
                            </Button>
                          </div>
                        ))}

                      {/* 4. Borderless Conversational Bot Replies */}
                      {msg.turns.map((turn) => (
                        <BotGroupTurnRow
                          key={turn.operationId}
                          turn={turn}
                          bot={botById.get(turn.botId)}
                          reassignedFromBot={
                            turn.reassignedFromBotId
                              ? botById.get(turn.reassignedFromBotId)
                              : undefined
                          }
                          defaultAgentRuntime={defaultAgentRuntime}
                          reassignCandidates={reassignCandidates}
                          live={
                            turn.status === 'running'
                              ? liveByConversationId.get(turn.conversationId)
                              : undefined
                          }
                          settled={settledDetailsByOperationId.get(turn.operationId)}
                          zh={zh}
                          actionBusy={turnActionOpId === turn.operationId}
                          onStopTurn={(bId) => void handleStop(bId)}
                          onRetryTurn={(opId) => void handleRetryTurn(opId)}
                          onReassignTurn={(opId, nextBotId) => void handleReassignTurn(opId, nextBotId)}
                          onResumePausedBot={(bId) => void handleResumePausedBot(bId)}
                          onQuoteReply={handleQuoteReply}
                          onForkToThread={() => void handleForkThreadFromMessage(msg.id)}
                          onOpenBotHome={(b) => void openBotHome(b)}
                          onOpenSubagent={(subId) =>
                            onSelectConversation(subId, undefined, { project: null, set: null })
                          }
                          onSendHtmlPrompt={handleSendHtmlPrompt}
                        />
                      ))}

                      {/* 5. Coalesced Quiet NO_REPLY Whisper */}
                      {quietLabel && (
                        <div className="pl-10 text-[11.5px] text-[var(--text-faint,var(--text-muted))]">
                          {quietLabel}
                        </div>
                      )}
                    </Fragment>
                  )
                })}
              </div>
            )}
          </div>
        </div>

        {/* Above-Composer Wait Transparency Bar */}
        <GroupTaskWaitsBar
          waits={combinedTaskWaits}
          zh={zh}
          onSelectConversation={(cid) => setSelectedWaitingConversationId(cid)}
        />

        {/* Inline Multi-Bot Approval / AskUser Dock */}
        {waitingSeats.length > 0 && selectedWaitingSeat && (
          <div className="shrink-0 pt-1">
            <div className="mx-auto flex w-full max-w-3xl items-center gap-2 px-6 pb-1">
              <span className="text-[11.5px] font-medium text-[var(--text-muted)]">
                {zh ? '等待你的确认：' : 'Awaiting your input:'}
              </span>
              <div className="flex flex-wrap items-center gap-1">
                {waitingSeats.map((ws) => {
                  const b = botById.get(ws.botId)
                  const active = ws.conversationId === selectedWaitingSeat.conversationId
                  return (
                    <button
                      key={ws.conversationId}
                      type="button"
                      onClick={() => setSelectedWaitingConversationId(ws.conversationId)}
                      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11.5px] font-medium transition-colors ${
                        active
                          ? 'border-[var(--accent)] bg-[color-mix(in_srgb,var(--accent)_10%,var(--theme-surface))] text-[var(--text)]'
                          : 'border-[var(--divider)] bg-[var(--theme-surface)] text-[var(--text-muted)] hover:text-[var(--text)]'
                      }`}
                    >
                      {b && <BotAvatar avatar={b.avatar} color={b.color} size={14} roundedFull />}
                      <span>{ws.botName}</span>
                    </button>
                  )
                })}
              </div>
            </div>
            <PendingInteractionSlot
              snapshot={interactionSnapshot}
              activeAgentRuntime={selectedWaitingSeat.runtime}
              onResolveToolConfirm={resolveToolConfirm}
              onResolveSessionConsent={resolveSessionConsent}
              onDismissUserPrompt={dismissUserPrompt}
              onPersistApprovedSandbox={persistApprovedSandbox}
            />
          </div>
        )}

        {/* Archived Group Banner OR Floating Kivio-Native Chat Composer (.chat-composer-shell) */}
        <div className="shrink-0 px-6 pb-4 pt-1">
          {room.archived ? (
            <div
              role="status"
              data-group-archived-banner
              className="mx-auto flex w-full max-w-3xl flex-wrap items-center justify-between gap-3 rounded-2xl border border-warning/30 bg-warning/10 px-4 py-3 text-[13px]"
            >
              <div className="flex min-w-0 items-center gap-2.5 text-[var(--text)]">
                <Archive size={16} className="shrink-0 text-warning" />
                <div className="min-w-0">
                  <div className="font-medium">
                    {zh ? '该群聊已归档' : 'This group is archived'}
                  </div>
                  <div className="text-[12px] text-[var(--text-muted)]">
                    {zh
                      ? '历史记录与群文件已保留，恢复群聊后可继续发言协作。'
                      : 'History and shared files are preserved. Restore the group to continue chatting.'}
                  </div>
                </div>
              </div>
              <Button
                variant="primary"
                size="sm"
                onClick={() => void handleRestoreArchivedRoom()}
              >
                <ArchiveRestore size={13.5} />
                {zh ? '恢复群聊' : 'Restore Group'}
              </Button>
            </div>
          ) : (
          <div className="relative mx-auto w-full max-w-3xl">
            {/* Hidden file input for Remote Web fallback */}
            <input
              ref={fileInputRef}
              type="file"
              multiple
              className="hidden"
              onChange={(e) => {
                const files = Array.from(e.target.files ?? [])
                e.target.value = ''
                if (files.length > 0) {
                  void appendAttachmentsFromFiles(files).catch((err) => {
                    notifyError(botErrorMessage(err))
                  })
                }
              }}
            />

            {/* @Mention & Folder Path Autocomplete Menu */}
            {activeMention && mentionCandidates.length > 0 && (
              <div
                className="kv-menu chat-motion-popover custom-scrollbar absolute bottom-full left-2 z-40 mb-2 max-h-60 w-72 overflow-y-auto"
                role="listbox"
              >
                {mentionCandidates.map((cand, idx) => {
                  const selected = idx === mentionIndex
                  return (
                    <button
                      key={cand.key}
                      type="button"
                      role="option"
                      aria-selected={selected}
                      onMouseDown={(e) => {
                        e.preventDefault()
                        if (cand.kind === 'folder') insertMentionCandidate(cand.path, true)
                        else insertMentionCandidate(cand.kind === 'everyone' ? cand.insertName : cand.name)
                      }}
                      className={`kv-menu-item flex w-full items-center gap-2.5 text-left ${
                        selected ? 'bg-[color-mix(in_srgb,var(--text)_7%,transparent)]' : ''
                      }`}
                    >
                      {cand.kind === 'everyone' ? (
                        <span className="flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-[color-mix(in_srgb,var(--text)_8%,transparent)] text-[var(--text-muted)]">
                          <Users size={12} />
                        </span>
                      ) : cand.kind === 'folder' ? (
                        <span className="flex h-5 w-5 shrink-0 items-center justify-center rounded bg-[color-mix(in_srgb,var(--text)_8%,transparent)] text-[var(--text-muted)]">
                          <FolderOpen size={12} />
                        </span>
                      ) : cand.bot ? (
                        <BotAvatar
                          avatar={cand.bot.avatar}
                          color={cand.bot.color}
                          size={20}
                          roundedFull
                        />
                      ) : null}
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-[12.5px] font-medium text-[var(--text)]">
                          {cand.kind === 'everyone'
                            ? cand.label
                            : cand.kind === 'folder'
                              ? `@${cand.name}`
                              : `@${cand.name}`}
                        </div>
                        <div className="truncate text-[11px] text-[var(--text-muted)]">
                          {cand.kind === 'folder' ? cand.path : cand.desc}
                        </div>
                      </div>
                    </button>
                  )
                })}
              </div>
            )}

            {/* Slash Commands Menu (`/compact`, `/thread`) */}
            {slashCandidates.length > 0 && !activeMention && (
              <div
                className="kv-menu chat-motion-popover absolute bottom-full left-2 z-40 mb-2 w-72"
                role="listbox"
              >
                {slashCandidates.map((item, idx) => (
                  <button
                    key={item.cmd}
                    type="button"
                    role="option"
                    aria-selected={idx === slashIndex}
                    onMouseDown={(e) => {
                      e.preventDefault()
                      insertSlashCommand(item.cmd)
                    }}
                    className={`kv-menu-item flex w-full flex-col items-start gap-0.5 text-left ${
                      idx === slashIndex ? 'bg-[color-mix(in_srgb,var(--text)_7%,transparent)]' : ''
                    }`}
                  >
                    <span className="font-mono text-[12.5px] font-medium text-[var(--text)]">
                      {item.label}
                    </span>
                    <span className="text-[11px] text-[var(--text-muted)]">{item.desc}</span>
                  </button>
                ))}
              </div>
            )}

            <div className="chat-composer-shell kv-group-composer-card relative rounded-2xl border px-3.5 pb-2.5 pt-3 transition-[box-shadow,border-color] duration-[var(--kv-dur-normal)] ease-[var(--kv-ease-out)]">
              {/* Quote Reply Bar */}
              {replyQuote && (
                <div className="mb-2 flex items-center gap-2 rounded-lg bg-[color-mix(in_srgb,var(--text)_4.5%,transparent)] px-2.5 py-1.5 text-[12px] text-[var(--text-muted)]">
                  <Quote size={12} className="shrink-0 text-[var(--accent)]" />
                  <span className="shrink-0 font-medium text-[var(--text)]">
                    @{replyQuote.authorName}
                  </span>
                  <span className="min-w-0 flex-1 truncate">{replyQuote.excerpt}</span>
                  <IconButton
                    size="xs"
                    variant="ghost"
                    label={zh ? '取消引用' : 'Clear quote'}
                    onClick={() => setReplyQuote(null)}
                  >
                    <X size={12} />
                  </IconButton>
                </div>
              )}

              {/* Pending Attachments Bar (reusing global ChatAttachments) */}
              {pendingAttachments.length > 0 && (
                <div className="mb-2">
                  <ChatAttachments
                    attachments={pendingAttachments}
                    variant="composer"
                    onRemove={(id) =>
                      setPendingAttachments((prev) => prev.filter((a) => a.id !== id))
                    }
                  />
                </div>
              )}

              <textarea
                ref={textareaRef}
                rows={1}
                value={draft}
                onChange={(e) => {
                  setDraft(e.target.value)
                  setCaretPos(e.target.selectionStart ?? e.target.value.length)
                }}
                onClick={(e) => setCaretPos(e.currentTarget.selectionStart ?? draft.length)}
                onKeyUp={(e) => setCaretPos(e.currentTarget.selectionStart ?? draft.length)}
                onKeyDown={handleTextareaKeyDown}
                onPaste={(e) => void handleComposerPaste(e)}
                placeholder={
                  activeThreadObj
                    ? (zh
                        ? `在「${activeThreadLabel}」发消息，输入 @ 点名或 / 指令，支持粘贴截图…`
                        : `Message "${activeThreadLabel}", @ to mention, / for commands, paste images…`)
                    : (zh
                        ? `在「${room.name}」发消息，输入 @ 点名或 / 指令，支持粘贴截图…`
                        : `Message ${room.name}, @ to mention, / for commands, paste images…`)
                }
                className="kv-group-composer-textarea custom-scrollbar"
              />

              {bareMentionBlocked && (
                <p className="pb-1 pl-1 text-[11.5px] text-warning" role="status">
                  {zh
                    ? '请补充要交代给成员的内容（或输入 /compact），避免发送纯 @点名。'
                    : 'Add message text after @mention (or /compact) before sending.'}
                </p>
              )}

              {/* Bottom Toolbar inside Composer Card */}
              <div className="flex items-center justify-between gap-2 pt-1">
                <div className="flex min-w-0 items-center gap-1">
                  <IconButton
                    size="sm"
                    shape="circle"
                    label={zh ? '添加图片或文件' : 'Attach image or file'}
                    onClick={() => void handlePickAttachments()}
                  >
                    <Paperclip size={15} strokeWidth={1.8} />
                  </IconButton>

                  <IconButton
                    size="sm"
                    shape="circle"
                    label={zh ? '插入 @ 点名' : 'Mention member'}
                    onClick={() => {
                      const el = textareaRef.current
                      const pos = el?.selectionStart ?? draft.length
                      const needSpace = pos > 0 && !/\s/.test(draft[pos - 1])
                      const ins = needSpace ? ' @' : '@'
                      const next = `${draft.slice(0, pos)}${ins}${draft.slice(pos)}`
                      const nextCaret = pos + ins.length
                      setDraft(next)
                      setCaretPos(nextCaret)
                      requestAnimationFrame(() => {
                        if (el) {
                          el.focus()
                          el.setSelectionRange(nextCaret, nextCaret)
                        }
                      })
                    }}
                  >
                    <AtSign size={15.5} strokeWidth={1.8} />
                  </IconButton>

                  <GroupAudiencePill
                    replyMode={room.replyMode}
                    audience={audience}
                    members={memberOptions}
                    botById={botById}
                    defaultAgentRuntime={defaultAgentRuntime}
                    zh={zh}
                    onSelectMode={(mode) => void handleChangeReplyMode(mode)}
                  />
                </div>

                {/* Circular Send / Stop Crossfade Slot (matching Kivio InputBar) */}
                <div className="chat-composer-send-slot relative h-8 w-8 shrink-0">
                  <button
                    type="button"
                    onClick={() => void handleSend()}
                    disabled={!canSend}
                    tabIndex={stopOwnsSendSlot ? -1 : undefined}
                    aria-hidden={stopOwnsSendSlot}
                    aria-label={zh ? '发送' : 'Send'}
                    title={
                      bareMentionBlocked
                        ? (zh ? '请补充消息正文' : 'Add message body')
                        : (zh ? '发送 (Enter)' : 'Send (Enter)')
                    }
                    className={`chat-composer-send absolute inset-0 flex items-center justify-center rounded-full transition-[opacity,transform,background-color,color] duration-[var(--kv-dur-fast)] ease-[var(--kv-ease-standard)] ${
                      stopOwnsSendSlot ? 'pointer-events-none scale-90 opacity-0' : 'opacity-100'
                    } ${canSend ? 'is-ready' : ''}`}
                  >
                    <ArrowUp size={15} strokeWidth={2} />
                  </button>
                  <button
                    type="button"
                    onClick={() => void handleStop(null)}
                    tabIndex={stopOwnsSendSlot ? undefined : -1}
                    aria-hidden={!stopOwnsSendSlot}
                    aria-label={zh ? '停止生成' : 'Stop generating'}
                    title={zh ? '停止全部群成员当前回合' : 'Stop all running turns'}
                    className={`absolute inset-0 flex items-center justify-center rounded-full bg-[var(--text)] text-[var(--theme-surface)] transition-[opacity,transform] duration-[var(--kv-dur-fast)] ease-[var(--kv-ease-standard)] hover:opacity-85 ${
                      stopOwnsSendSlot ? 'opacity-100' : 'pointer-events-none scale-90 opacity-0'
                    }`}
                  >
                    <Square size={11.5} strokeWidth={2.4} fill="currentColor" />
                  </button>
                </div>
              </div>
            </div>
          </div>
          )}
        </div>
      </div>

      {/* Right Group Side Panel (.chat-dock-shell) */}
      <BotGroupSidePanel
        open={inspectorOpen}
        toolbarInTitlebar={!usesNativeTitlebar}
        toolbarHost={usesNativeTitlebar ? null : dockToolbarHost}
        width={inspectorWidth}
        room={room}
        threadId={threadId}
        messages={messages}
        botById={botById}
        defaultAgentRuntime={defaultAgentRuntime}
        liveByConversationId={liveByConversationId}
        settledDetailsByOperationId={settledDetailsByOperationId}
        waitingConversationIds={waitingConversationIds}
        lang={lang}
        onWidthChange={setInspectorWidth}
        onClose={closeInspector}
        onRoomUpdated={(updated) => {
          setPageRoom(updated)
          void loadLatestPage(true)
        }}
        onRoomDeleted={() => {
          closeInspector()
          onNewConversation()
        }}
        onMentionMember={handleMentionReply}
        onOpenBotHome={(b) => void openBotHome(b)}
        onJumpToMessage={handleJumpToMessage}
      />
    </>
  )
}
