import type { BotsSnapshot, BotSummary } from './botContracts'
import { environmentReadScope, environmentView, subscribeEnvironmentView } from './environmentView'
import { onRemoteBridgeTeardown } from './remoteBridge'
import { api, isTauriRuntime } from './tauri'

// An accepted empty list and a host that has not answered yet are distinct.
const pendingSnapshot: BotsSnapshot = { bots: [], groupRooms: [] }
let currentSnapshot: BotsSnapshot = pendingSnapshot
const MAX_SESSION_BOTS_CACHE = 8
const sessionBotsSnapshots = new Map<number, BotsSnapshot>()

function rememberSessionBotsSnapshot(session: number, snapshot: BotsSnapshot) {
  if (session <= 0) return
  sessionBotsSnapshots.delete(session)
  sessionBotsSnapshots.set(session, snapshot)
  if (sessionBotsSnapshots.size > MAX_SESSION_BOTS_CACHE) {
    sessionBotsSnapshots.delete(sessionBotsSnapshots.keys().next().value!)
  }
}

let initialized = false
let subscriptionGeneration = 0
let unlistenBotsChanged: (() => void) | null = null
let snapshotEpoch = 0
let snapshotLoadFailed = false
let loadingPromise: Promise<BotsSnapshot> | null = null
let refreshQueued = false
let botsTransform: ((bots: BotSummary[]) => BotSummary[]) | null = null
const listeners = new Set<() => void>()
const initErrorHandlers = new Set<(err: unknown) => void>()

const MAX_DIRTY_REFRESH_RETRIES = 4

function emit() {
  for (const listener of listeners) {
    listener()
  }
}

function reportInitError(err: unknown) {
  for (const handler of initErrorHandlers) {
    handler(err)
  }
}

export function setBotsSnapshotTransform(transform: ((bots: BotSummary[]) => BotSummary[]) | null) {
  botsTransform = transform
  if (transform && currentSnapshot !== pendingSnapshot && currentSnapshot.bots.length > 0) {
    const normalized = transform(currentSnapshot.bots)
    if (normalized !== currentSnapshot.bots) {
      currentSnapshot = { ...currentSnapshot, bots: normalized }
      rememberSessionBotsSnapshot(environmentReadScope(), currentSnapshot)
      emit()
    }
  }
}

export function setBotsSnapshotLocal(next: BotsSnapshot) {
  snapshotEpoch += 1
  snapshotLoadFailed = false
  const rawBots = Array.isArray(next?.bots) ? next.bots : []
  currentSnapshot = {
    bots: botsTransform ? botsTransform(rawBots) : rawBots,
    groupRooms: Array.isArray(next?.groupRooms)
      ? next.groupRooms
      : (currentSnapshot.groupRooms ?? []),
  }
  rememberSessionBotsSnapshot(environmentReadScope(), currentSnapshot)
  emit()
}

export async function refreshBotsSnapshot(): Promise<BotsSnapshot> {
  if (!isTauriRuntime() || typeof api.botsGetSnapshot !== 'function') {
    return currentSnapshot
  }
  if (loadingPromise) {
    refreshQueued = true
    return loadingPromise
  }
  const view = environmentView()
  const runFetch = async (): Promise<BotsSnapshot> => {
    let dirtyRetries = 0
    do {
      refreshQueued = false
      const startEpoch = snapshotEpoch
      const snapshot = await Promise.resolve(api.botsGetSnapshot())
      if (view !== environmentView()) return currentSnapshot
      if (snapshot && Array.isArray(snapshot.bots)) {
        if (snapshotEpoch === startEpoch) {
          setBotsSnapshotLocal(snapshot)
        } else if (dirtyRetries < MAX_DIRTY_REFRESH_RETRIES) {
          // A local optimistic write (e.g. markBotActivitySeen) or event bumped snapshotEpoch
          // while this fetch was in flight; chain a follow-up fetch before resolving callers
          // so callers like `await refreshBotsSnapshot()` observe reconciled server state.
          dirtyRetries += 1
          refreshQueued = true
        } else {
          setBotsSnapshotLocal(snapshot)
        }
      }
    } while (refreshQueued)
    return currentSnapshot
  }
  const req = runFetch()
    .catch((err) => {
      if (view === environmentView() && currentSnapshot === pendingSnapshot) {
        snapshotLoadFailed = true
        emit()
      }
      throw err
    })
    .finally(() => {
      if (loadingPromise === req) {
        loadingPromise = null
      }
    })
  loadingPromise = req
  return req
}

function releaseEventSubscription() {
  subscriptionGeneration += 1
  initialized = false
  const unlisten = unlistenBotsChanged
  unlistenBotsChanged = null
  if (unlisten) {
    try {
      unlisten()
    } catch {
      // Bridge may already be closed.
    }
  }
}

function ensureEventSubscription() {
  if (initialized || !isTauriRuntime()) return
  initialized = true
  const gen = subscriptionGeneration
  if (typeof api.onBotsChanged === 'function') {
    void Promise.resolve(
      api.onBotsChanged((snapshot) => {
        if (gen !== subscriptionGeneration) return
        if (snapshot && Array.isArray(snapshot.bots)) {
          setBotsSnapshotLocal(snapshot)
        } else if (!snapshot && listeners.size) {
          void refreshBotsSnapshot().catch(() => {})
        }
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
        unlistenBotsChanged = typeof unlisten === 'function' ? unlisten : null
      })
      .catch((err) => {
        if (gen === subscriptionGeneration) {
          initialized = false
        }
        reportInitError(err)
      })
  }
}

function ensureInitialized() {
  if (!isTauriRuntime()) return
  ensureEventSubscription()
  if (currentSnapshot === pendingSnapshot) {
    const view = environmentView()
    void refreshBotsSnapshot().catch((err) => {
      if (view !== environmentView()) return
      // Initial load failure must not stay silent when a UI subscriber registered an error handler.
      reportInitError(err)
    })
  }
}

onRemoteBridgeTeardown(() => {
  // Release any previous local/remote listener before resetting so switching back from a
  // remote host to the local Tauri window never leaks duplicate `bots-changed` listeners.
  releaseEventSubscription()
  queueMicrotask(() => {
    if (listeners.size > 0 && isTauriRuntime()) {
      ensureEventSubscription()
    }
  })
})

subscribeEnvironmentView(() => {
  loadingPromise = null
  refreshQueued = false
  snapshotLoadFailed = false
  snapshotEpoch += 1
  const nextSession = environmentReadScope()
  const remembered = nextSession > 0 ? sessionBotsSnapshots.get(nextSession) : undefined
  currentSnapshot = remembered ?? pendingSnapshot
  emit()
  if (listeners.size > 0) {
    ensureEventSubscription()
    void refreshBotsSnapshot().catch(() => {})
  }
})

export function subscribeBotsSnapshot(
  listener: () => void,
  onInitError?: (err: unknown) => void,
): () => void {
  if (onInitError) initErrorHandlers.add(onInitError)
  ensureInitialized()
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
    if (onInitError) initErrorHandlers.delete(onInitError)
  }
}

export function getBotsSnapshotSync(): BotsSnapshot {
  return currentSnapshot
}

export function isPendingBotsSnapshot(snapshot: BotsSnapshot): boolean {
  return snapshot === pendingSnapshot
}

export function isBotsSnapshotLoading(snapshot: BotsSnapshot): boolean {
  return snapshot === pendingSnapshot && isTauriRuntime() && !snapshotLoadFailed
}
