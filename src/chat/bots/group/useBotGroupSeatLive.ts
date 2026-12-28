import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react'
import { subscribeChatProtocol, syncChatProtocol } from '../../../api/chatProtocol'
import { getSettingsCached, subscribeSettings } from '../../../api/settingsCache'
import { api, isTauriRuntime, type AskUserPromptPayload } from '../../../api/tauri'
import type {
  BotGroupMemberSeat,
  BotGroupMessage,
  BotSummary,
} from '../../../api/botContracts'
import type { ChatToolPayload } from '../../../generated/chatProtocol'
import { chatApi } from '../../api'
import {
  createRunInteractionInbox,
  type ConversationWaitKind,
  type RunInteractionSnapshot,
} from '../../runInteractionInbox'
import type {
  AgentRuntimeConfig,
  ChatMessage,
  ChatToolArtifact,
  ToolCallRecord,
} from '../../types'

export type SharedRunInteractionInbox = ReturnType<typeof createRunInteractionInbox>

/**
 * 复用 `Chat.tsx` 持有的窗口级 `RunInteractionInbox` 单例，确保打开群聊时
 * 后台已到达的席位工具审批 / 会话授权 / 追问立即可见并可操作，彻底消除审批死锁。
 */
export const BotGroupInteractionInboxContext = createContext<SharedRunInteractionInbox | null>(null)

export interface BotGroupSeatLiveProjection {
  runId: string | null
  running: boolean
  text: string
  reasoning: string
  tools: ChatToolPayload[]
  activeToolName: string | null
  statusNote: string | null
}

export interface SettledGroupTurnDetails {
  reasoning: string
  toolCalls: ToolCallRecord[]
  artifacts: ChatToolArtifact[]
}

export interface WaitingGroupSeat {
  botId: string
  botName: string
  conversationId: string
  kind: ConversationWaitKind
  runtime: AgentRuntimeConfig
}

const DEFAULT_BUILTIN_RUNTIME: AgentRuntimeConfig = { kind: 'builtin' }

/**
 * 与后端 `src-tauri/src/bots/mod.rs::resolve_effective_bot_runtime_and_model` 对齐：
 * 当 Bot 配置 `followDefault: true` 时解析全局聊天默认运行时（并把纯 `chat` 模式规范化为 `builtin`），
 * 确保外部 CLI 席位审批卡与状态徽标正确识别外部运行时。
 */
export function resolveEffectiveBotRuntime(
  bot: BotSummary | undefined,
  defaultAgentRuntime?: AgentRuntimeConfig | null,
): AgentRuntimeConfig {
  const raw = !bot
    ? DEFAULT_BUILTIN_RUNTIME
    : bot.runtime.followDefault
      ? (defaultAgentRuntime ?? DEFAULT_BUILTIN_RUNTIME)
      : (bot.runtime.agentRuntime ?? DEFAULT_BUILTIN_RUNTIME)
  if (!raw || raw.kind === 'chat') {
    return DEFAULT_BUILTIN_RUNTIME
  }
  return raw
}

export function formatBotRuntimeBadge(
  bot: BotSummary | undefined,
  defaultAgentRuntime: AgentRuntimeConfig,
  zh: boolean,
): string {
  if (!bot) return zh ? '内置' : 'Built-in'
  const rt = resolveEffectiveBotRuntime(bot, defaultAgentRuntime)
  if (rt.kind === 'external' && rt.externalAgentId) {
    const agent = rt.externalAgentId
    return agent.charAt(0).toUpperCase() + agent.slice(1)
  }
  if (!bot.runtime.followDefault && bot.runtime.model) {
    const model = bot.runtime.model
    const slash = model.lastIndexOf('/')
    return slash >= 0 ? model.slice(slash + 1) : model
  }
  return zh ? '内置模型' : 'Built-in'
}

/**
 * 从席位会话消息列表中按 `operationId`（对应 user message id `bgt_op_*`）提取已完结回合的
 * 思考链、持久工具调用记录与交付物（供 `BotGroupRoomView` 展示工具摘要与 `html_render`）。
 */
export function extractSettledTurnDetails(
  messages: readonly ChatMessage[],
): Map<string, SettledGroupTurnDetails> {
  const map = new Map<string, SettledGroupTurnDetails>()
  for (let i = 0; i < messages.length; i += 1) {
    const msg = messages[i]
    if (msg.role !== 'user' || !msg.id) continue
    const reasoningParts: string[] = []
    const toolCalls: ToolCallRecord[] = []
    const seenToolIds = new Set<string>()
    const artifacts: ChatToolArtifact[] = []
    for (let j = i + 1; j < messages.length; j += 1) {
      const next = messages[j]
      if (next.role === 'user') break
      if (next.role !== 'assistant') continue
      if (next.reasoning?.trim()) {
        reasoningParts.push(next.reasoning.trim())
      }
      const nextTools = next.tool_calls ?? next.toolCalls ?? []
      for (const tc of nextTools) {
        const key = tc.id || tc.toolCallId || tc.callId || tc.call_id || ''
        if (key && seenToolIds.has(key)) continue
        if (key) seenToolIds.add(key)
        toolCalls.push(tc)
      }
      if (next.artifacts?.length) {
        artifacts.push(...next.artifacts)
      }
    }
    if (reasoningParts.length > 0 || toolCalls.length > 0 || artifacts.length > 0) {
      map.set(msg.id, {
        reasoning: reasoningParts.join('\n\n'),
        toolCalls,
        artifacts,
      })
    }
  }
  return map
}

export function useBotGroupSeatLive(
  seats: readonly BotGroupMemberSeat[],
  botById: ReadonlyMap<string, BotSummary>,
  roomMessages: readonly BotGroupMessage[] = [],
): {
  liveByConversationId: ReadonlyMap<string, BotGroupSeatLiveProjection>
  settledDetailsByOperationId: ReadonlyMap<string, SettledGroupTurnDetails>
  defaultAgentRuntime: AgentRuntimeConfig
  waitingSeats: readonly WaitingGroupSeat[]
  selectedWaitingSeat: WaitingGroupSeat | null
  setSelectedWaitingConversationId: (conversationId: string) => void
  interactionSnapshot: RunInteractionSnapshot
  resolveToolConfirm: (
    interactionId: string,
    approved: boolean,
    always?: boolean,
    permissionMode?: string | null,
  ) => Promise<boolean>
  resolveSessionConsent: (granted: boolean) => Promise<boolean>
  dismissUserPrompt: (conversationId: string, runId: string, interactionId: string) => void
  persistApprovedSandbox: (
    conversationId: string,
    runtime: AgentRuntimeConfig,
    sandbox: string,
  ) => Promise<void>
} {
  const [liveMap, setLiveMap] = useState<Map<string, BotGroupSeatLiveProjection>>(() => new Map())
  const [settledDetailsMap, setSettledDetailsMap] = useState<Map<string, SettledGroupTurnDetails>>(
    () => new Map(),
  )
  const [defaultAgentRuntime, setDefaultAgentRuntime] = useState<AgentRuntimeConfig>(
    DEFAULT_BUILTIN_RUNTIME,
  )
  const [selectedWaitingConvId, setSelectedWaitingConvId] = useState<string | null>(null)
  const seatIdsKey = useMemo(() => seats.map((s) => s.conversationId).sort().join(','), [seats])
  const seatConvIdSet = useMemo(() => new Set(seats.map((s) => s.conversationId)), [seats])
  const seatSetRef = useRef(seatConvIdSet)
  seatSetRef.current = seatConvIdSet

  const sharedInbox = useContext(BotGroupInteractionInboxContext)
  const [fallbackInbox] = useState<SharedRunInteractionInbox | null>(() =>
    sharedInbox
      ? null
      : createRunInteractionInbox({
          confirmTool: api.chatConfirmToolCall,
          respondConsent: api.chatRespondSessionConsent,
        }),
  )
  const interactionInbox = sharedInbox ?? fallbackInbox!
  const ownsInbox = !sharedInbox

  const interactionSnapshot = useSyncExternalStore(
    interactionInbox.subscribe,
    interactionInbox.getSnapshot,
    interactionInbox.getSnapshot,
  )

  // Read & subscribe to global settings so `followDefault` bots resolve their true default runtime
  useEffect(() => {
    let disposed = false
    const applySettings = (settings: { chat?: { defaultAgentRuntime?: AgentRuntimeConfig } } | null) => {
      if (disposed) return
      const rt = settings?.chat?.defaultAgentRuntime
      setDefaultAgentRuntime(rt && rt.kind !== 'chat' ? rt : DEFAULT_BUILTIN_RUNTIME)
    }
    void getSettingsCached()
      .then((s) => applySettings(s))
      .catch(() => {})
    const unsub = subscribeSettings((s) => applySettings(s))
    return () => {
      disposed = true
      unsub()
    }
  }, [])

  // Subscribe to live + snapshot chat protocol events for active room seats
  useEffect(() => {
    if (!isTauriRuntime() || seatConvIdSet.size === 0) return
    let disposed = false
    let cleanup: (() => void) | undefined

    void subscribeChatProtocol((event) => {
      if (disposed || event.scope !== 'run') return
      if (!seatSetRef.current.has(event.conversationId)) return
      const convId = event.conversationId

      // 1. Only feed fallback inbox when mounted standalone (outside Chat.tsx).
      //    In the real app, `Chat.tsx` already feeds the shared singleton `interactionInbox`.
      if (ownsInbox) {
        if (event.type === 'run_started') {
          interactionInbox.observe({ kind: 'runStarted', conversationId: convId, runId: event.runId })
        } else if (
          event.type === 'run_completed'
          || event.type === 'run_failed'
          || event.type === 'run_cancelled'
        ) {
          interactionInbox.observe({ kind: 'runTerminal', conversationId: convId, runId: event.runId })
        } else if (event.type === 'stream_attempt_discarded') {
          interactionInbox.observe({
            kind: 'attemptDiscarded',
            conversationId: convId,
            runId: event.runId,
            toolIds: event.toolIds,
          })
        } else if (event.type === 'tool_approval_requested') {
          interactionInbox.observe({
            kind: 'toolRequested',
            payload: {
              conversationId: convId,
              runId: event.runId,
              messageId: event.messageId,
              interactionId: event.interactionId,
              toolCallId: event.toolCallId,
              name: event.name,
              source: event.source,
              serverId: event.serverId,
              target: event.target,
              argumentsPreview: event.argumentsPreview,
              sensitivity: event.sensitivity,
            },
          })
        } else if (event.type === 'tool_approval_withdrawn') {
          interactionInbox.observe({
            kind: 'toolWithdrawn',
            conversationId: convId,
            interactionId: event.interactionId,
          })
        } else if (event.type === 'session_consent_requested') {
          interactionInbox.observe({
            kind: 'consentRequested',
            payload: {
              conversationId: convId,
              runId: event.runId,
              messageId: event.messageId,
            },
          })
        } else if (event.type === 'session_consent_resolved') {
          interactionInbox.observe({
            kind: 'consentResolved',
            conversationId: convId,
            runId: event.runId,
          })
        } else if (event.type === 'user_prompt_requested') {
          interactionInbox.observe({
            kind: 'userPromptRequested',
            payload: {
              conversationId: convId,
              runId: event.runId,
              messageId: event.messageId,
              interactionId: event.interactionId,
              toolCallId: event.toolCallId,
              id: event.toolCallId,
              name: event.name,
              source: event.source,
              prompt: event.prompt as AskUserPromptPayload,
              structuredContent: event.structuredContent,
            },
          })
        } else if (event.type === 'user_prompt_resolved') {
          interactionInbox.observe({
            kind: 'userAnswered',
            conversationId: convId,
            runId: event.runId,
            interactionId: event.interactionId,
          })
        }
      }

      // 2. Project live streaming text, reasoning, and tool indicators
      setLiveMap((prev) => {
        const cur = prev.get(convId) ?? {
          runId: event.runId,
          running: true,
          text: '',
          reasoning: '',
          tools: [],
          activeToolName: null,
          statusNote: null,
        }
        let next: BotGroupSeatLiveProjection | null = null

        if (event.type === 'run_started') {
          next = {
            runId: event.runId,
            running: true,
            text: '',
            reasoning: '',
            tools: [],
            activeToolName: null,
            statusNote: null,
          }
        } else if (event.type === 'text_delta') {
          next = {
            ...cur,
            runId: event.runId,
            running: true,
            text: cur.text + event.delta,
          }
        } else if (event.type === 'text_segment_replaced') {
          next = {
            ...cur,
            runId: event.runId,
            running: true,
            text: event.content || event.text,
          }
        } else if (event.type === 'reasoning_delta') {
          next = {
            ...cur,
            runId: event.runId,
            running: true,
            reasoning: cur.reasoning + event.delta,
          }
        } else if (event.type === 'stream_attempt_discarded') {
          next = {
            ...cur,
            text: '',
            reasoning: '',
          }
        } else if (event.type === 'tool_updated') {
          const filtered = cur.tools.filter((t) => t.id !== event.tool.id)
          const tools = [...filtered, event.tool]
          const runningTool = [...tools]
            .reverse()
            .find((t) => t.status === 'running' || t.status === 'pending')
          next = {
            ...cur,
            runId: event.runId,
            running: true,
            tools,
            activeToolName: runningTool?.name ?? null,
          }
        } else if (event.type === 'status_note_updated') {
          next = {
            ...cur,
            statusNote: event.note,
          }
        } else if (
          event.type === 'run_completed'
          || event.type === 'run_failed'
          || event.type === 'run_cancelled'
        ) {
          next = {
            ...cur,
            runId: event.runId,
            running: false,
            text: event.full || cur.text,
            activeToolName: null,
            statusNote: null,
          }
        }

        if (!next) return prev
        const copy = new Map(prev)
        copy.set(convId, next)
        return copy
      })
    })
      .then((unsub) => {
        if (disposed) unsub()
        else cleanup = unsub
      })
      .catch(() => {})

    // Sync protocol state for all active seats so cold-boot / unseen runs hydrate immediately
    for (const convId of seatConvIdSet) {
      void syncChatProtocol(convId).catch(() => {})
    }

    return () => {
      disposed = true
      cleanup?.()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [interactionInbox, ownsInbox, seatIdsKey])

  // Incrementally load persisted seat conversation details (Tool Trace + html_render) ONLY for
  // seat conversations whose settled turn signature actually changed (never re-fetching unchanged seats).
  const loadedSeatSignaturesRef = useRef<Map<string, string>>(new Map())
  const settledDetailsByConvRef = useRef<Map<string, Map<string, SettledGroupTurnDetails>>>(
    new Map(),
  )
  const seatFetchSeqRef = useRef<Map<string, number>>(new Map())

  const perConvSignatures = useMemo(() => {
    const byConv = new Map<string, string[]>()
    for (const msg of roomMessages) {
      for (const turn of msg.turns) {
        if (
          turn.status === 'completed'
          || turn.status === 'failed'
          || turn.status === 'stopped'
        ) {
          const list = byConv.get(turn.conversationId) ?? []
          list.push(`${turn.operationId}:${turn.status}:${turn.completedAt ?? 0}`)
          byConv.set(turn.conversationId, list)
        }
      }
    }
    const sigs = new Map<string, string>()
    for (const [cid, ops] of byConv) {
      sigs.set(cid, ops.join(','))
    }
    return sigs
  }, [roomMessages])

  const settledConvSignature = useMemo(
    () =>
      [...perConvSignatures.entries()]
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([cid, sig]) => `${cid}=${sig}`)
        .join('|'),
    [perConvSignatures],
  )

  useEffect(() => {
    if (!isTauriRuntime() || perConvSignatures.size === 0) {
      loadedSeatSignaturesRef.current.clear()
      settledDetailsByConvRef.current.clear()
      setSettledDetailsMap((prev) => (prev.size === 0 ? prev : new Map()))
      return
    }
    let disposed = false
    const rebuildMerged = () => {
      const merged = new Map<string, SettledGroupTurnDetails>()
      for (const perConv of settledDetailsByConvRef.current.values()) {
        for (const [opId, detail] of perConv) {
          merged.set(opId, detail)
        }
      }
      setSettledDetailsMap(merged)
    }

    // Prune seat conversations that left the current room/thread view
    let pruned = false
    for (const existingCid of [...loadedSeatSignaturesRef.current.keys()]) {
      if (!perConvSignatures.has(existingCid)) {
        loadedSeatSignaturesRef.current.delete(existingCid)
        settledDetailsByConvRef.current.delete(existingCid)
        pruned = true
      }
    }
    if (pruned) rebuildMerged()

    const dirtyEntries: Array<[string, string]> = []
    for (const [cid, sig] of perConvSignatures) {
      if (loadedSeatSignaturesRef.current.get(cid) !== sig) {
        dirtyEntries.push([cid, sig])
      }
    }
    if (dirtyEntries.length === 0) return

    void Promise.all(
      dirtyEntries.map(async ([convId, sig]) => {
        const seq = (seatFetchSeqRef.current.get(convId) ?? 0) + 1
        seatFetchSeqRef.current.set(convId, seq)
        try {
          const conv = await chatApi.getConversation(convId)
          if (disposed || seatFetchSeqRef.current.get(convId) !== seq) return false
          settledDetailsByConvRef.current.set(convId, extractSettledTurnDetails(conv?.messages ?? []))
          loadedSeatSignaturesRef.current.set(convId, sig)
          return true
        } catch {
          return false
        }
      }),
    ).then((changedFlags) => {
      if (!disposed && changedFlags.some(Boolean)) {
        rebuildMerged()
      }
    })
    return () => {
      disposed = true
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [settledConvSignature])

  const waitingSeats = useMemo<WaitingGroupSeat[]>(() => {
    const out: WaitingGroupSeat[] = []
    for (const seat of seats) {
      const kind = interactionSnapshot.waitingConversations.get(seat.conversationId)
      if (!kind) continue
      const bot = botById.get(seat.botId)
      out.push({
        botId: seat.botId,
        botName: bot?.name ?? seat.botId,
        conversationId: seat.conversationId,
        kind,
        runtime: resolveEffectiveBotRuntime(bot, defaultAgentRuntime),
      })
    }
    return out
  }, [botById, defaultAgentRuntime, interactionSnapshot.waitingConversations, seats])

  const selectedWaitingSeat = useMemo<WaitingGroupSeat | null>(() => {
    if (waitingSeats.length === 0) return null
    return (
      waitingSeats.find((s) => s.conversationId === selectedWaitingConvId) ?? waitingSeats[0]
    )
  }, [selectedWaitingConvId, waitingSeats])

  useEffect(() => {
    const targetConvId = selectedWaitingSeat?.conversationId ?? null
    if (targetConvId) {
      interactionInbox.activate(targetConvId)
      return
    }
    const currentActive = interactionInbox.getSnapshot().activeConversationId
    if (currentActive && seatSetRef.current.has(currentActive)) {
      interactionInbox.activate(null)
    }
  }, [interactionInbox, selectedWaitingSeat?.conversationId])

  useEffect(() => () => {
    const currentActive = interactionInbox.getSnapshot().activeConversationId
    if (currentActive && seatSetRef.current.has(currentActive)) {
      interactionInbox.activate(null)
    }
  }, [interactionInbox])

  const resolveToolConfirm = useCallback(
    (
      interactionId: string,
      approved: boolean,
      always = false,
      permissionMode: string | null = null,
    ) =>
      interactionInbox.respondTool({
        interactionId,
        approved,
        always,
        permissionMode,
      }),
    [interactionInbox],
  )

  const resolveSessionConsent = useCallback(
    (granted: boolean) => interactionInbox.respondConsent(granted),
    [interactionInbox],
  )

  const dismissUserPrompt = useCallback(
    (conversationId: string, runId: string, interactionId: string) => {
      interactionInbox.observe({
        kind: 'userAnswered',
        conversationId,
        runId,
        interactionId,
      })
    },
    [interactionInbox],
  )

  const persistApprovedSandbox = useCallback(
    async (conversationId: string, runtime: AgentRuntimeConfig, sandbox: string) => {
      try {
        await chatApi.setAgentRuntime(conversationId, {
          ...runtime,
          kind: 'external',
          externalSandbox: sandbox,
        })
      } catch (err) {
        console.error('Failed to persist group seat sandbox mode:', err)
      }
    },
    [],
  )

  return {
    liveByConversationId: liveMap,
    settledDetailsByOperationId: settledDetailsMap,
    defaultAgentRuntime,
    waitingSeats,
    selectedWaitingSeat,
    setSelectedWaitingConversationId: setSelectedWaitingConvId,
    interactionSnapshot,
    resolveToolConfirm,
    resolveSessionConsent,
    dismissUserPrompt,
    persistApprovedSandbox,
  }
}
