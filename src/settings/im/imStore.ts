import { useCallback, useEffect, useReducer, useState, useSyncExternalStore } from 'react'
import {
  getBotsSnapshotSync,
  isBotsSnapshotLoading,
  refreshBotsSnapshot,
  subscribeBotsSnapshot,
} from '../../api/botsSnapshotCache'
import { api, isTauriRuntime } from '../../api/tauri'
import { environmentView, subscribeEnvironmentView } from '../../api/environmentView'
import { onRemoteBridgeTeardown } from '../../api/remoteBridge'
import type { ImChannelStatus, ImChannelSummary, ImPairingRequest, ImSnapshot } from '../../api/imContracts'

export function statusBadgeInfo(status: ImChannelStatus, zh: boolean): {
  label: string
  dotClass: string
  textClass: string
} {
  switch (status) {
    case 'connected':
      return {
        label: zh ? '在线' : 'Connected',
        dotClass: 'bg-success',
        textClass: 'text-success',
      }
    case 'connecting':
      return {
        label: zh ? '连接中…' : 'Connecting…',
        dotClass: 'bg-accent',
        textClass: 'text-accent',
      }
    case 'reconnecting':
      return {
        label: zh ? '重连中…' : 'Reconnecting…',
        dotClass: 'bg-warning',
        textClass: 'text-warning',
      }
    case 'paused':
      return {
        label: zh ? 'Bot 已暂停' : 'Bot Paused',
        dotClass: 'bg-warning',
        textClass: 'text-warning',
      }
    case 'error':
      return {
        label: zh ? '连接异常' : 'Error',
        dotClass: 'bg-danger',
        textClass: 'text-danger',
      }
    default:
      return {
        label: zh ? '未连接' : 'Disconnected',
        dotClass: 'bg-[var(--text-muted)]',
        textClass: 'text-[var(--text-muted)]',
      }
  }
}

const EMPTY_SNAPSHOT: ImSnapshot = { channels: [], pairings: [] }

let currentSnapshot: ImSnapshot = EMPTY_SNAPSHOT
let loadedOnce = false
let loadFailed = false
let inFlight: Promise<ImSnapshot> | null = null
let subscribed = false
let subscriptionGeneration = 0
let unlistenImChanged: (() => void) | null = null
const listeners = new Set<() => void>()

function emitImSnapshot() {
  for (const fn of listeners) fn()
}

function normalizeImSnapshot(next: ImSnapshot | null | undefined): ImSnapshot {
  if (!next || typeof next !== 'object') return EMPTY_SNAPSHOT
  return {
    channels: Array.isArray(next.channels) ? next.channels : [],
    pairings: Array.isArray(next.pairings) ? next.pairings : [],
  }
}

export function publishImSnapshot(next: ImSnapshot | null | undefined) {
  currentSnapshot = normalizeImSnapshot(next)
  loadedOnce = true
  loadFailed = false
  emitImSnapshot()
}

function releaseEventSubscription() {
  subscriptionGeneration += 1
  subscribed = false
  const unlisten = unlistenImChanged
  unlistenImChanged = null
  if (unlisten) {
    try {
      unlisten()
    } catch {
      // Bridge may already be closed.
    }
  }
}

function ensureEventSubscription() {
  if (subscribed || !isTauriRuntime()) return
  subscribed = true
  const gen = subscriptionGeneration
  void Promise.resolve(
    api.onImChanged((snapshot) => {
      if (gen !== subscriptionGeneration) return
      publishImSnapshot(snapshot)
    }),
  )
    .then((unlisten) => {
      if (gen !== subscriptionGeneration) {
        if (typeof unlisten === 'function') {
          try {
            unlisten()
          } catch {
            // Ignore cleanup error for retired subscription.
          }
        }
        return
      }
      unlistenImChanged = typeof unlisten === 'function' ? unlisten : null
    })
    .catch(() => {
      if (gen === subscriptionGeneration) {
        subscribed = false
      }
    })
}

export async function refreshImSnapshot(): Promise<ImSnapshot> {
  if (!isTauriRuntime()) {
    loadedOnce = true
    loadFailed = false
    emitImSnapshot()
    return currentSnapshot
  }
  ensureEventSubscription()
  if (inFlight) return inFlight
  const view = environmentView()
  const beforeRefresh = currentSnapshot
  inFlight = api
    .imSnapshot()
    .then((snap) => {
      if (environmentView() === view && currentSnapshot === beforeRefresh) publishImSnapshot(snap)
      return currentSnapshot
    })
    .catch((err) => {
      if (environmentView() === view && currentSnapshot === beforeRefresh) {
        loadFailed = true
        emitImSnapshot()
      }
      throw err
    })
    .finally(() => {
      if (environmentView() === view) inFlight = null
    })
  return inFlight
}

onRemoteBridgeTeardown(() => {
  releaseEventSubscription()
  queueMicrotask(() => {
    if (listeners.size > 0 && isTauriRuntime()) {
      ensureEventSubscription()
    }
  })
})

subscribeEnvironmentView(() => {
  inFlight = null
  loadedOnce = false
  loadFailed = false
  currentSnapshot = EMPTY_SNAPSHOT
  emitImSnapshot()
  if (listeners.size > 0) {
    ensureEventSubscription()
    void refreshImSnapshot().catch(() => {})
  }
})

export function useImSnapshot(): { snapshot: ImSnapshot; loading: boolean } {
  const [state, setState] = useState<{ snapshot: ImSnapshot; loading: boolean }>(() => ({
    snapshot: currentSnapshot,
    loading: !loadedOnce && !loadFailed,
  }))

  useEffect(() => {
    const onUpdate = () => {
      setState({
        snapshot: currentSnapshot,
        loading: !loadedOnce && !loadFailed,
      })
    }
    listeners.add(onUpdate)
    ensureEventSubscription()
    if (!loadedOnce) {
      void refreshImSnapshot().catch(() => {
        if (listeners.has(onUpdate)) {
          setState({ snapshot: currentSnapshot, loading: false })
        }
      })
    } else {
      onUpdate()
    }
    return () => {
      listeners.delete(onUpdate)
    }
  }, [])

  return state
}

const subscribeImBots = (listener: () => void) => subscribeBotsSnapshot(listener)

export function useImBotsList() {
  const snapshot = useSyncExternalStore(subscribeImBots, getBotsSnapshotSync, getBotsSnapshotSync)
  const refreshBots = useCallback(async () => {
    await refreshBotsSnapshot()
  }, [])
  return {
    bots: snapshot.bots,
    loading: isBotsSnapshotLoading(snapshot),
    refreshBots,
  }
}

export function usePendingImPairings(pairings: ImPairingRequest[]) {
  const [, tick] = useReducer((count: number) => count + 1, 0)
  const now = Math.floor(Date.now() / 1000)
  const active = pairings.filter((pairing) => pairing.expiresAt > now)
  const nextExpiry = active.reduce((earliest, pairing) => Math.min(earliest, pairing.expiresAt), Infinity)

  useEffect(() => {
    if (nextExpiry === Infinity) return
    const delay = Math.min(30_000, Math.max(0, nextExpiry * 1000 - Date.now()))
    const timer = window.setTimeout(tick, delay)
    return () => window.clearTimeout(timer)
  }, [now, nextExpiry])

  return { pairings: active, now }
}

export function needsWechatRescan(channel: ImChannelSummary): boolean {
  return channel.platform === 'wechat' && (
    channel.health.status === 'error' ||
    !channel.hasCredentials ||
    /\b403\b|(?:^|\D)-14\b|会话已过期|凭据已失效|缺少.*凭据|session.*expir|expired.*session|missing.*credentials|credentials.*missing/i
      .test(channel.health.lastError ?? '')
  )
}

export function imErrorMessage(err: unknown, zh: boolean): string {
  if (typeof err === 'string' && err.trim()) return err
  if (err && typeof err === 'object' && 'message' in err) {
    if (typeof err.message === 'string' && err.message.trim()) return err.message
  }
  return zh ? '操作失败，请稍后重试' : 'Something went wrong. Please try again.'
}
