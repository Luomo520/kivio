import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const { teardownCallbacks } = vi.hoisted(() => ({
  teardownCallbacks: new Set<() => void>(),
}))

vi.mock('./remoteBridge', () => ({
  onRemoteBridgeTeardown: (cb: () => void) => {
    teardownCallbacks.add(cb)
    return () => {
      teardownCallbacks.delete(cb)
    }
  },
  isRemoteWebSession: () => false,
}))

vi.mock('./tauri', () => ({
  isTauriRuntime: () => true,
  api: {
    botsGetSnapshot: vi.fn(),
    onBotsChanged: vi.fn(),
    imSnapshot: vi.fn(),
    onImChanged: vi.fn(),
  },
}))

import { api } from './tauri'
import { selectEnvironmentView } from './environmentView'
import {
  getBotsSnapshotSync,
  refreshBotsSnapshot,
  setBotsSnapshotLocal,
  subscribeBotsSnapshot,
} from './botsSnapshotCache'
import { refreshImSnapshot } from '../settings/im/imStore'

function triggerTeardown() {
  for (const cb of [...teardownCallbacks]) cb()
}

describe('botsSnapshotCache & imStore environment/teardown lifecycle (R5)', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  afterEach(() => {
    selectEnvironmentView('', true)
  })

  it('fetches botsGetSnapshot exactly once on environment switch and releases previous listeners on teardown', async () => {
    const unlistenBots1 = vi.fn()
    const unlistenBots2 = vi.fn()
    const unlistenIm1 = vi.fn()
    const unlistenIm2 = vi.fn()

    vi.mocked(api.onBotsChanged)
      .mockResolvedValueOnce(unlistenBots1)
      .mockResolvedValueOnce(unlistenBots2)
    vi.mocked(api.onImChanged)
      .mockResolvedValueOnce(unlistenIm1)
      .mockResolvedValueOnce(unlistenIm2)
    vi.mocked(api.botsGetSnapshot).mockResolvedValue({ bots: [], groupRooms: [] })
    vi.mocked(api.imSnapshot).mockResolvedValue({ channels: [], pairings: [] })

    const unsub = subscribeBotsSnapshot(() => {})
    await Promise.resolve()
    await Promise.resolve()
    await refreshImSnapshot()
    await Promise.resolve()

    // Switching to a brand-new remote host must issue exactly ONE botsGetSnapshot RPC (no double-fetch).
    vi.mocked(api.botsGetSnapshot).mockClear()
    selectEnvironmentView('remote-host-single-rpc', false)
    await Promise.resolve()
    await Promise.resolve()
    expect(api.botsGetSnapshot).toHaveBeenCalledTimes(1)

    // Remote bridge teardown must invoke prior unlisten handles before re-subscribing.
    triggerTeardown()
    await Promise.resolve()
    await Promise.resolve()
    expect(unlistenBots1).toHaveBeenCalledTimes(1)
    expect(unlistenIm1).toHaveBeenCalledTimes(1)
    expect(api.onBotsChanged).toHaveBeenCalledTimes(2)

    unsub()
  })

  it('keeps refreshBotsSnapshot chained until dirty snapshotEpoch follow-up finishes', async () => {
    let resolveFirst!: (snap: { bots: []; groupRooms: [] }) => void
    const first = new Promise<{ bots: []; groupRooms: [] }>((resolve) => { resolveFirst = resolve })
    let resolveSecond!: (snap: { bots: []; groupRooms: [] }) => void
    const second = new Promise<{ bots: []; groupRooms: [] }>((resolve) => { resolveSecond = resolve })

    vi.mocked(api.botsGetSnapshot)
      .mockImplementationOnce(() => first)
      .mockImplementationOnce(() => second)

    const pending = refreshBotsSnapshot()
    let resolved = false
    void pending.then(() => { resolved = true })

    // Local mutation bumps snapshotEpoch while first fetch is in flight.
    setBotsSnapshotLocal({ bots: [], groupRooms: [] })
    resolveFirst({ bots: [], groupRooms: [] })
    await Promise.resolve()
    await Promise.resolve()
    expect(resolved).toBe(false)
    expect(api.botsGetSnapshot).toHaveBeenCalledTimes(2)

    resolveSecond({ bots: [], groupRooms: [] })
    const result = await pending
    expect(resolved).toBe(true)
    expect(result).toBe(getBotsSnapshotSync())
  })
})
