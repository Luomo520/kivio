import { useCallback, useEffect, useMemo, useSyncExternalStore } from 'react'
import { isTauriRuntime } from '../../api/tauri'
import { portableBotAvatar, type BotAvatar, type BotSummary } from '../../api/botContracts'
import type {
  AutomationBotRef,
  AutomationLinkedEnvironmentBots,
  AutomationPeerBotsSnapshot,
  BotNodeData,
} from '../../api/automationContracts'
import {
  getSharedEnvironmentRegistry,
  syncPeerLinkBetweenEnvironments,
  useEditorOwner,
  useEnvironmentRuntimeSnapshot,
} from '../../environment-runtime/public/index'
import { getBotsSnapshotSync, resolveBotByRef, useBotsSnapshot } from '../public/bots'
import { automationApi } from './api'

export interface ResolvedAutomationBot {
  id: string
  name: string
  avatar: BotAvatar
  color: string
  paused: boolean
  soulSummary?: string | null
  isRemote: boolean
  environmentId?: string
  environmentLabel?: string
  reachable: boolean
  fromSnapshotFallback?: boolean
}

export interface AutomationRemoteBotGroup {
  environmentId: string
  label: string
  reachable: boolean
  error?: string
  bots: ResolvedAutomationBot[]
}

const DEFAULT_AVATAR: BotAvatar = { kind: 'mascot', id: 'kivio' }
const DEFAULT_COLOR = '#1d6bf0'

interface PeerBotsStoreState {
  ownerKey: string
  loading: boolean
  loadedAt: number
  snapshot: AutomationPeerBotsSnapshot | null
}

const INITIAL_STATE: PeerBotsStoreState = {
  ownerKey: '',
  loading: false,
  loadedAt: 0,
  snapshot: null,
}

let storeState: PeerBotsStoreState = INITIAL_STATE
let inflightKey: string | null = null
let inflightPromise: Promise<void> | null = null
const listeners = new Set<() => void>()
const autoSyncedPairs = new Set<string>()

function emit() {
  for (const listener of listeners) listener()
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getSnapshot(): PeerBotsStoreState {
  return storeState
}

export async function refreshAutomationPeerBots(ownerKey = '', force = false): Promise<void> {
  if (typeof automationApi.peerBots !== 'function') return
  if (!force && inflightPromise && inflightKey === ownerKey) {
    return inflightPromise
  }
  if (!force && storeState.ownerKey === ownerKey && Date.now() - storeState.loadedAt < 4_000) {
    return
  }
  inflightKey = ownerKey
  storeState = {
    ...storeState,
    ownerKey,
    loading: true,
  }
  emit()

  const task = (async () => {
    try {
      const snap = await automationApi.peerBots()
      if (inflightKey !== ownerKey) return
      storeState = {
        ownerKey,
        loading: false,
        loadedAt: Date.now(),
        snapshot: snap ?? { environments: [] },
      }
    } catch {
      if (inflightKey !== ownerKey) return
      storeState = {
        ...storeState,
        ownerKey,
        loading: false,
        loadedAt: Date.now(),
      }
    } finally {
      if (inflightKey === ownerKey) {
        inflightPromise = null
      }
      emit()
    }
  })()

  inflightPromise = task
  return task
}

export function resetAutomationPeerBotsForTest(): void {
  storeState = INITIAL_STATE
  inflightKey = null
  inflightPromise = null
  autoSyncedPairs.clear()
  emit()
}

function isSameOrLocalEnvironment(
  candidateEnvId: string | null | undefined,
  localEnvironmentId: string | null | undefined,
  ownerId: string,
): boolean {
  const trimmed = candidateEnvId?.trim()
  if (!trimmed || trimmed.toLowerCase() === 'local') return true
  if (localEnvironmentId && trimmed === localEnvironmentId) return true
  if (ownerId && trimmed === ownerId) return true
  return false
}

function toLocalResolvedBot(bot: BotSummary): ResolvedAutomationBot {
  return {
    id: bot.id,
    name: bot.name,
    avatar: bot.avatar,
    color: bot.color || DEFAULT_COLOR,
    paused: Boolean(bot.paused),
    soulSummary: bot.soulSummary ?? null,
    isRemote: false,
    reachable: true,
  }
}

function toRemoteGroup(env: AutomationLinkedEnvironmentBots): AutomationRemoteBotGroup {
  const reachable = env.status === 'reachable'
  return {
    environmentId: env.environmentId,
    label: env.label || env.environmentId.slice(0, 8),
    reachable,
    error: env.error,
    bots: (env.bots ?? []).map((bot) => ({
      id: bot.id,
      name: bot.name,
      avatar: bot.avatar ? portableBotAvatar(bot.avatar) : DEFAULT_AVATAR,
      color: bot.color?.trim() || DEFAULT_COLOR,
      paused: Boolean(bot.paused),
      soulSummary: bot.soulSummary ?? null,
      isRemote: true,
      environmentId: env.environmentId,
      environmentLabel: env.label || env.environmentId.slice(0, 8),
      reachable,
    })),
  }
}

export function resolveAutomationBotSync(
  botData: Pick<
    BotNodeData,
    'botId' | 'environmentId' | 'environmentLabel' | 'botName' | 'botAvatar' | 'botColor'
  > | null | undefined,
): ResolvedAutomationBot | null {
  const botId = botData?.botId?.trim()
  if (!botId) return null
  const localBots = getBotsSnapshotSync().bots
  const peerSnap = storeState.snapshot
  const localEnvId = peerSnap?.localEnvironmentId ?? null
  if (isSameOrLocalEnvironment(botData?.environmentId, localEnvId, storeState.ownerKey)) {
    const found = resolveBotByRef(localBots, { id: botId, name: botId })
    return found ? toLocalResolvedBot(found) : null
  }
  const envId = botData!.environmentId!.trim()
  const remoteEnv = peerSnap?.environments.find((item) => item.environmentId === envId)
  const remoteBot = remoteEnv?.bots.find((b) => b.id === botId || b.name === botId)
  if (remoteEnv && remoteBot) {
    return {
      id: remoteBot.id,
      name: remoteBot.name,
      avatar: remoteBot.avatar ? portableBotAvatar(remoteBot.avatar) : DEFAULT_AVATAR,
      color: remoteBot.color?.trim() || DEFAULT_COLOR,
      paused: Boolean(remoteBot.paused),
      soulSummary: remoteBot.soulSummary ?? null,
      isRemote: true,
      environmentId: remoteEnv.environmentId,
      environmentLabel: remoteEnv.label || botData?.environmentLabel || envId.slice(0, 8),
      reachable: remoteEnv.status === 'reachable',
    }
  }
  if (botData?.botName?.trim() || remoteEnv) {
    return {
      id: botId,
      name: botData?.botName?.trim() || botId,
      avatar: botData?.botAvatar ? portableBotAvatar(botData.botAvatar) : DEFAULT_AVATAR,
      color: botData?.botColor?.trim() || DEFAULT_COLOR,
      paused: false,
      isRemote: true,
      environmentId: envId,
      environmentLabel: remoteEnv?.label || botData?.environmentLabel?.trim() || envId.slice(0, 8),
      reachable: Boolean(remoteEnv && remoteEnv.status === 'reachable'),
      fromSnapshotFallback: true,
    }
  }
  return null
}

export function useAutomationBotDirectory(options?: { readonly active?: boolean }) {
  const active = options?.active ?? true
  const { bots: localRawBots } = useBotsSnapshot()
  const peerState = useSyncExternalStore(subscribe, getSnapshot, getSnapshot)
  const ownerId = useEditorOwner(getSharedEnvironmentRegistry())
  const envRuntime = useEnvironmentRuntimeSnapshot()

  const connectedRemoteEntries = useMemo(
    () =>
      envRuntime.entries.filter((entry) => {
        const id = entry.target.environmentId
        if (!entry.enabled || id === ownerId) return false
        return envRuntime.states[id]?.phase === 'connected'
      }),
    [envRuntime.entries, envRuntime.states, ownerId],
  )

  const canQueryPeers = isTauriRuntime() || connectedRemoteEntries.length > 0 || Boolean(ownerId)

  useEffect(() => {
    if (!active || !canQueryPeers) return
    void refreshAutomationPeerBots(ownerId, false)
  }, [active, canQueryPeers, ownerId])

  // Auto-heal persistent links when two online environments are connected in the workbench
  // so cross-device Bots show up immediately without manual pairing codes.
  useEffect(() => {
    if (!active || !ownerId || connectedRemoteEntries.length === 0) return
    const knownReachable = new Set(
      (peerState.snapshot?.environments ?? [])
        .filter((env) => env.status === 'reachable')
        .map((env) => env.environmentId),
    )
    const missing = connectedRemoteEntries.filter((entry) => {
      const targetId = entry.target.environmentId
      const gen = envRuntime.states[targetId]?.generation ?? 0
      const key = `${ownerId}::${targetId}::${gen}`
      if (knownReachable.has(targetId) || autoSyncedPairs.has(key)) return false
      autoSyncedPairs.add(key)
      return true
    })
    if (missing.length === 0) return
    let cancelled = false
    void Promise.all(
      missing.map((entry) =>
        syncPeerLinkBetweenEnvironments(ownerId, entry.target.environmentId).catch(() => false),
      ),
    ).then((outcomes) => {
      if (!cancelled && outcomes.some(Boolean)) {
        void refreshAutomationPeerBots(ownerId, true)
      }
    })
    return () => {
      cancelled = true
    }
  }, [active, connectedRemoteEntries, envRuntime.states, ownerId, peerState.snapshot])

  const localEnvironmentId = peerState.snapshot?.localEnvironmentId ?? (ownerId || null)
  const localLabel = useMemo(() => {
    if (peerState.snapshot?.localLabel?.trim()) return peerState.snapshot.localLabel.trim()
    const entry = envRuntime.entries.find((e) => e.target.environmentId === ownerId)
    return entry?.target.label?.trim() || ''
  }, [envRuntime.entries, ownerId, peerState.snapshot?.localLabel])

  const localBots = useMemo(() => localRawBots.map(toLocalResolvedBot), [localRawBots])

  const remoteGroups = useMemo(() => {
    const groups = (peerState.snapshot?.environments ?? [])
      .filter((env) => !isSameOrLocalEnvironment(env.environmentId, localEnvironmentId, ownerId))
      .map(toRemoteGroup)
    return groups
  }, [localEnvironmentId, ownerId, peerState.snapshot?.environments])

  const resolveBot = useCallback(
    (
      botData:
        | Pick<
            BotNodeData,
            'botId' | 'environmentId' | 'environmentLabel' | 'botName' | 'botAvatar' | 'botColor'
          >
        | null
        | undefined,
    ): ResolvedAutomationBot | null => {
      const botId = botData?.botId?.trim()
      if (!botId) return null
      if (isSameOrLocalEnvironment(botData?.environmentId, localEnvironmentId, ownerId)) {
        const found = resolveBotByRef(localRawBots, { id: botId, name: botId })
        return found ? toLocalResolvedBot(found) : null
      }
      const envId = botData!.environmentId!.trim()
      const group = remoteGroups.find((g) => g.environmentId === envId)
      const remoteBot = group?.bots.find((b) => b.id === botId || b.name === botId)
      if (remoteBot) return remoteBot
      const runtimeLabel = envRuntime.entries.find((e) => e.target.environmentId === envId)?.target.label
      return {
        id: botId,
        name: botData?.botName?.trim() || botId,
        avatar: botData?.botAvatar ? portableBotAvatar(botData.botAvatar) : DEFAULT_AVATAR,
        color: botData?.botColor?.trim() || DEFAULT_COLOR,
        paused: false,
        isRemote: true,
        environmentId: envId,
        environmentLabel:
          group?.label || runtimeLabel?.trim() || botData?.environmentLabel?.trim() || envId.slice(0, 8),
        reachable: Boolean(group?.reachable),
        fromSnapshotFallback: true,
      }
    },
    [envRuntime.entries, localEnvironmentId, localRawBots, ownerId, remoteGroups],
  )

  const resolveMetaRef = useCallback(
    (ref: AutomationBotRef): ResolvedAutomationBot | null =>
      resolveBot({
        botId: ref.botId,
        environmentId: ref.environmentId ?? undefined,
        environmentLabel: ref.environmentLabel ?? undefined,
        botName: ref.botName ?? undefined,
        botAvatar: ref.botAvatar ?? undefined,
        botColor: ref.botColor ?? undefined,
      }),
    [resolveBot],
  )

  const refresh = useCallback(async () => {
    if (ownerId && connectedRemoteEntries.length > 0) {
      await Promise.all(
        connectedRemoteEntries.map((entry) =>
          syncPeerLinkBetweenEnvironments(ownerId, entry.target.environmentId).catch(() => false),
        ),
      )
    }
    await refreshAutomationPeerBots(ownerId, true)
  }, [connectedRemoteEntries, ownerId])

  return {
    localEnvironmentId,
    localLabel,
    localBots,
    remoteGroups,
    loadingPeers: peerState.loading,
    refresh,
    resolveBot,
    resolveMetaRef,
  }
}
