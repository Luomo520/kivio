import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import { createPortal } from 'react-dom'
import { open as openDialog } from '../../../api/environmentDialog'
import {
  Archive,
  ArchiveRestore,
  ArrowUpRight,
  AtSign,
  Brain,
  Check,
  Clock,
  Crown,
  ExternalLink,
  Files,
  FolderOpen,
  FolderPlus,
  Globe,
  LayoutDashboard,
  Loader2,
  Play,
  Plus,
  Save,
  Settings2,
  Trash2,
  UserMinus,
  UserPlus,
  X,
} from 'lucide-react'
import type { AutomationLinkedEnvironmentBots } from '../../../api/automationContracts'
import type {
  BotGroupAttachment,
  BotGroupMemoryDocument,
  BotGroupMessage,
  BotGroupRemoteMember,
  BotGroupReplyMode,
  BotGroupRoom,
  BotSummary,
} from '../../../api/botContracts'
import {
  environmentCapabilities,
  environmentView,
  subscribeEnvironmentCapabilities,
  subscribeEnvironmentView,
} from '../../../api/environmentView'
import { isRemoteWebSession } from '../../../api/remoteBridge'
import type { ScheduledTask } from '../../../api/scheduledTaskContracts'
import { api, isTauriRuntime } from '../../../api/tauri'
import { Button, IconButton } from '../../../components/Button'
import { notifyError } from '../../../components/appNoticeStore'
import { confirmDialog } from '../../../components/dialogQueue'
import type { Lang } from '../../../components/i18n'
import { Input, Select, TextArea, Toggle } from '../../../settings/public/controls'
import { htmlRenderReferenceFromToolCall } from '../../artifactPresentation'
import { openAttachment } from '../../attachmentPreview'
import { setHash } from '../../chatRoutes'
import { DOCK_MAX_WIDTH, DOCK_MIN_WIDTH } from '../../dock/RightDock'
import { SidebarToggleIcon } from '../../SidebarToggleIcon'
import type { AgentRuntimeConfig } from '../../types'
import { BotAvatar } from '../BotAvatar'
import {
  botErrorMessage,
  confirmAndDeleteBotGroup,
  refreshBotsSnapshot,
  useBotsSnapshot,
} from '../botsStore'
import { BotGroupAvatar } from './BotGroupAvatar'
import {
  formatBotRuntimeBadge,
  type BotGroupSeatLiveProjection,
  type SettledGroupTurnDetails,
} from './useBotGroupSeatLive'

export type GroupSideTab = 'settings' | 'files' | 'memory'

const SIDE_TABS = [
  { id: 'settings' as const, icon: Settings2, zh: '成员', en: 'Members', titleZh: '成员与设置', titleEn: 'Members & Settings' },
  { id: 'files' as const, icon: Files, zh: '文件', en: 'Files', titleZh: '文件与产出', titleEn: 'Files & Pages' },
  { id: 'memory' as const, icon: Brain, zh: '记忆', en: 'Memory', titleZh: '群记忆与定时', titleEn: 'Memory & Schedules' },
] as const

const MAX_GROUP_FOLDERS = 8
const MAX_GROUP_MEMBERS = 12

function encodeReplyMode(mode: BotGroupReplyMode): string {
  if (mode.kind === 'all') return 'all'
  if (mode.kind === 'mentions') return 'mentions'
  return `bot:${mode.botId}`
}

function decodeReplyMode(val: string, memberIds: readonly string[]): BotGroupReplyMode {
  if (val === 'all') return { kind: 'all' }
  if (val === 'mentions') return { kind: 'mentions' }
  if (val.startsWith('bot:')) {
    const id = val.slice(4)
    if (memberIds.includes(id)) return { kind: 'bot', botId: id }
  }
  return { kind: 'mentions' }
}

export interface BotGroupSidePanelProps {
  open: boolean
  toolbarInTitlebar?: boolean
  toolbarHost?: HTMLDivElement | null
  width: number
  room: BotGroupRoom
  threadId: string | null
  messages: readonly BotGroupMessage[]
  botById: ReadonlyMap<string, BotSummary>
  defaultAgentRuntime: AgentRuntimeConfig
  liveByConversationId: ReadonlyMap<string, BotGroupSeatLiveProjection>
  settledDetailsByOperationId: ReadonlyMap<string, SettledGroupTurnDetails>
  waitingConversationIds: ReadonlySet<string>
  lang: Lang
  onWidthChange: (width: number) => void
  onClose: () => void
  onRoomUpdated: (room: BotGroupRoom) => void
  onRoomDeleted: (groupId: string) => void
  onMentionMember: (botName: string) => void
  onOpenBotHome: (bot: BotSummary) => void
  onJumpToMessage?: (messageId: string) => void
}

export function BotGroupSidePanel({
  open,
  toolbarInTitlebar = false,
  toolbarHost = null,
  width,
  room,
  threadId,
  messages,
  botById,
  defaultAgentRuntime,
  liveByConversationId,
  settledDetailsByOperationId,
  waitingConversationIds,
  lang,
  onWidthChange,
  onClose,
  onRoomUpdated,
  onRoomDeleted,
  onMentionMember,
  onOpenBotHome,
  onJumpToMessage,
}: BotGroupSidePanelProps) {
  const zh = lang === 'zh'
  const { bots } = useBotsSnapshot()
  const [tab, setTab] = useState<GroupSideTab>('settings')

  const envView = useSyncExternalStore(subscribeEnvironmentView, environmentView, environmentView)
  const capabilities = useSyncExternalStore(
    subscribeEnvironmentCapabilities,
    environmentCapabilities,
    environmentCapabilities,
  )
  const canEditFolders =
    capabilities.sessionTier === 'local_admin'
    || capabilities.sessionTier === 'owner_full_device'
  const canPickNativeFolder = envView.primaryLocal && !isRemoteWebSession() && capabilities.hostPhysicalTools

  // Left-edge resize drag matching RightDock.tsx
  const shellRef = useRef<HTMLElement>(null)
  const dragStateRef = useRef<{ startX: number; startWidth: number; width: number; raf: number } | null>(null)
  const stopResizeRef = useRef<(() => void) | null>(null)

  useEffect(() => () => {
    stopResizeRef.current?.()
  }, [])

  const handleResizeStart = useCallback(
    (e: ReactPointerEvent<HTMLDivElement>) => {
      e.preventDefault()
      stopResizeRef.current?.()
      const startWidth = shellRef.current?.getBoundingClientRect().width ?? width
      dragStateRef.current = { startX: e.clientX, startWidth, width: startWidth, raf: 0 }

      const applyWidth = (nextWidth: number) => {
        shellRef.current?.style.setProperty('--chat-dock-width', `${nextWidth}px`)
        toolbarHost?.parentElement?.style.setProperty('--chat-dock-width', `${nextWidth}px`)
      }

      const onMove = (moveEvent: PointerEvent) => {
        const state = dragStateRef.current
        if (!state) return
        const delta = state.startX - moveEvent.clientX
        const nextWidth = Math.min(
          DOCK_MAX_WIDTH,
          Math.max(DOCK_MIN_WIDTH, Math.round(state.startWidth + delta)),
        )
        state.width = nextWidth
        if (!state.raf) {
          state.raf = window.requestAnimationFrame(() => {
            state.raf = 0
            applyWidth(state.width)
          })
        }
      }

      const cleanup = (commit: boolean) => {
        window.removeEventListener('pointermove', onMove)
        window.removeEventListener('pointerup', onUp)
        window.removeEventListener('pointercancel', onCancel)
        window.removeEventListener('blur', onCancel)
        stopResizeRef.current = null
        const state = dragStateRef.current
        dragStateRef.current = null
        if (!state) return
        if (state.raf) window.cancelAnimationFrame(state.raf)
        if (commit) {
          applyWidth(state.width)
          if (state.width !== Math.round(startWidth)) onWidthChange(state.width)
        }
      }

      const onUp = () => cleanup(true)
      const onCancel = () => cleanup(false)
      stopResizeRef.current = () => cleanup(false)
      window.addEventListener('pointermove', onMove)
      window.addEventListener('pointerup', onUp)
      window.addEventListener('pointercancel', onCancel)
      window.addEventListener('blur', onCancel)
    },
    [onWidthChange, toolbarHost, width],
  )

  // Settings drafts
  const [nameDraft, setNameDraft] = useState(room.name)
  const [instructionsDraft, setInstructionsDraft] = useState(room.instructions ?? '')
  const [savingMeta, setSavingMeta] = useState(false)
  const [savedMetaTick, setSavedMetaTick] = useState(false)
  const [folderInput, setFolderInput] = useState('')
  const [showFolderInput, setShowFolderInput] = useState(false)
  const [addMemberOpen, setAddMemberOpen] = useState(false)
  const [peerEnvs, setPeerEnvs] = useState<AutomationLinkedEnvironmentBots[]>([])
  const [loadingPeers, setLoadingPeers] = useState(false)

  useEffect(() => {
    setNameDraft(room.name)
  }, [room.id, room.name])

  useEffect(() => {
    setInstructionsDraft(room.instructions ?? '')
  }, [room.id, room.instructions])

  // Load paired remote bots when adding members
  useEffect(() => {
    if (!open || !addMemberOpen || !isTauriRuntime()) return
    let disposed = false
    setLoadingPeers(true)
    void api
      .automationPeerBots()
      .then((snap) => {
        if (!disposed) setPeerEnvs(snap.environments ?? [])
      })
      .catch(() => {
        if (!disposed) setPeerEnvs([])
      })
      .finally(() => {
        if (!disposed) setLoadingPeers(false)
      })
    return () => {
      disposed = true
    }
  }, [addMemberOpen, open])

  const memberIds = useMemo(() => room.members.map((m) => m.botId), [room.members])
  const memberBots = useMemo(
    () => room.members.map((m) => botById.get(m.botId)).filter((b): b is BotSummary => Boolean(b)),
    [botById, room.members],
  )
  const folders = room.folders ?? []
  const remoteMembers = room.remoteMembers ?? []
  const isolatedMemory = room.isolatedMemory !== false
  const isArchived = Boolean(room.archived)

  const commitRoomUpdate = useCallback(
    async (patch: Parameters<typeof api.botGroupRoomUpdate>[0]) => {
      setSavingMeta(true)
      try {
        const updated = await api.botGroupRoomUpdate(patch)
        onRoomUpdated(updated)
        void refreshBotsSnapshot()
        setSavedMetaTick(true)
        window.setTimeout(() => setSavedMetaTick(false), 1200)
      } catch (err) {
        notifyError(botErrorMessage(err))
      } finally {
        setSavingMeta(false)
      }
    },
    [onRoomUpdated],
  )

  const handleSaveName = () => {
    const trimmed = nameDraft.trim()
    if (!trimmed || trimmed === room.name) {
      setNameDraft(room.name)
      return
    }
    void commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      name: trimmed,
    })
  }

  const handleSaveInstructions = () => {
    const normalized = instructionsDraft.trim()
    const current = (room.instructions ?? '').trim()
    if (normalized === current) return
    void commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      instructions: normalized || null,
      instructionsSet: true,
    })
  }

  const handleAddFolderPath = async (rawPath: string) => {
    const clean = rawPath.trim()
    if (!clean) return
    if (folders.includes(clean)) {
      setFolderInput('')
      return
    }
    if (folders.length >= MAX_GROUP_FOLDERS) {
      notifyError(
        zh
          ? `每个群聊最多绑定 ${MAX_GROUP_FOLDERS} 个授权工作目录。`
          : `Up to ${MAX_GROUP_FOLDERS} folders are allowed per group.`,
      )
      return
    }
    setFolderInput('')
    setShowFolderInput(false)
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      folders: [...folders, clean],
    })
  }

  const handlePickFolder = async () => {
    if (!canPickNativeFolder) return
    try {
      const selected = await openDialog({
        directory: true,
        multiple: false,
        title: zh ? '选择群授权工作目录' : 'Choose authorized group folder',
      })
      const path = Array.isArray(selected) ? selected[0] : selected
      if (typeof path === 'string' && path.trim()) {
        await handleAddFolderPath(path)
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleRemoveFolder = async (folder: string) => {
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      folders: folders.filter((f) => f !== folder),
    })
  }

  const handleAddLocalMember = async (bot: BotSummary) => {
    if (memberIds.includes(bot.id)) return
    if (memberIds.length + remoteMembers.length >= MAX_GROUP_MEMBERS) {
      notifyError(
        zh
          ? `单个群聊最多支持 ${MAX_GROUP_MEMBERS} 位成员。`
          : `A group room supports up to ${MAX_GROUP_MEMBERS} members.`,
      )
      return
    }
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      botIds: [...memberIds, bot.id],
    })
  }

  const handleRemoveLocalMember = async (botId: string) => {
    if (memberIds.length <= 1 && remoteMembers.length === 0) {
      notifyError(zh ? '群聊至少需要保留一位成员。' : 'At least one member must remain in the group.')
      return
    }
    const nextIds = memberIds.filter((id) => id !== botId)
    if (nextIds.length < 2 && remoteMembers.length === 0) {
      notifyError(zh ? '本机群聊至少需要 2 位成员。' : 'A group room requires at least 2 members.')
      return
    }
    const nextReplyMode =
      room.replyMode.kind === 'bot' && room.replyMode.botId === botId
        ? ({ kind: 'mentions' } as const)
        : undefined
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      botIds: nextIds,
      ...(nextReplyMode ? { replyMode: nextReplyMode } : {}),
    })
  }

  const handleAddRemoteMember = async (
    env: AutomationLinkedEnvironmentBots,
    entry: AutomationLinkedEnvironmentBots['bots'][number],
  ) => {
    const memberKey = `remote:${env.environmentId}:${entry.id}`
    if (remoteMembers.some((rm) => rm.memberKey === memberKey)) return
    const nextRemote: BotGroupRemoteMember = {
      memberKey,
      environmentId: env.environmentId,
      environmentLabel: env.label,
      botId: entry.id,
      botName: entry.name,
      avatar: entry.avatar ?? null,
      color: entry.color ?? null,
      soulSummary: entry.soulSummary ?? null,
    }
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      remoteMembers: [...remoteMembers, nextRemote],
    })
  }

  const handleRemoveRemoteMember = async (memberKey: string) => {
    await commitRoomUpdate({
      groupId: room.id,
      revision: room.revision,
      remoteMembers: remoteMembers.filter((rm) => rm.memberKey !== memberKey),
    })
  }

  const handleArchiveToggle = async () => {
    try {
      const updated = await api.botGroupRoomArchive(room.id, !isArchived)
      onRoomUpdated(updated)
      void refreshBotsSnapshot()
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleDeleteGroup = async () => {
    try {
      const ok = await confirmAndDeleteBotGroup(room, zh)
      if (!ok) return
      await refreshBotsSnapshot()
      onRoomDeleted(room.id)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  // Tab 2: Files & Pages aggregation
  const groupAttachments = useMemo(() => {
    const items: Array<{ messageId: string; createdAt: number; attachment: BotGroupAttachment }> = []
    for (const msg of messages) {
      for (const att of msg.attachments ?? []) {
        items.push({ messageId: msg.id, createdAt: msg.createdAt, attachment: att })
      }
    }
    return items.reverse()
  }, [messages])

  const groupHtmlPages = useMemo(() => {
    const pages: Array<{
      key: string
      messageId: string
      conversationId: string
      botName: string
      attachmentId: string
      title: string
    }> = []
    const seen = new Set<string>()
    for (const msg of messages) {
      for (const turn of msg.turns) {
        const detail = settledDetailsByOperationId.get(turn.operationId)
        for (const tc of detail?.toolCalls ?? []) {
          const ref = htmlRenderReferenceFromToolCall(tc)
          if (!ref) continue
          const key = `${turn.conversationId}:${ref.attachmentId}`
          if (seen.has(key)) continue
          seen.add(key)
          pages.push({
            key,
            messageId: msg.id,
            conversationId: turn.conversationId,
            botName: turn.botName,
            attachmentId: ref.attachmentId,
            title: ref.title || (zh ? '页面产出' : 'Rendered Page'),
          })
        }
      }
    }
    return pages.reverse()
  }, [messages, settledDetailsByOperationId, zh])

  // Tab 3: GROUP_MEMORY.md + Group Scheduled Tasks
  const [memoryDoc, setMemoryDoc] = useState<BotGroupMemoryDocument | null>(null)
  const [memoryDraft, setMemoryDraft] = useState('')
  const [memoryLoading, setMemoryLoading] = useState(false)
  const [memorySaving, setMemorySaving] = useState(false)
  const [memorySaved, setMemorySaved] = useState(false)

  const [groupTasks, setGroupTasks] = useState<ScheduledTask[]>([])
  const [tasksLoading, setTasksLoading] = useState(false)
  const [newTaskOpen, setNewTaskOpen] = useState(false)
  const [newTaskName, setNewTaskName] = useState('')
  const [newTaskPrompt, setNewTaskPrompt] = useState('')
  const [newTaskHour, setNewTaskHour] = useState('09:00')
  const [creatingTask, setCreatingTask] = useState(false)

  const loadMemoryAndTasks = useCallback(async () => {
    if (!isTauriRuntime()) return
    setMemoryLoading(true)
    setTasksLoading(true)
    try {
      const [doc, schedSnap] = await Promise.all([
        api.botGroupRoomMemoryRead(room.id).catch(() => null),
        api.scheduledTasksSnapshot().catch(() => null),
      ])
      if (doc) {
        setMemoryDoc(doc)
        setMemoryDraft(doc.content)
      }
      if (schedSnap) {
        const prefix = `group:${room.id}`
        setGroupTasks(
          schedSnap.tasks.filter(
            (task) => task.conversationId === prefix || task.conversationId.startsWith(`${prefix}:`),
          ),
        )
      }
    } finally {
      setMemoryLoading(false)
      setTasksLoading(false)
    }
  }, [room.id])

  useEffect(() => {
    if (!open || tab !== 'memory') return
    void loadMemoryAndTasks()
  }, [loadMemoryAndTasks, open, tab])

  const handleSaveMemory = async () => {
    if (memorySaving) return
    setMemorySaving(true)
    try {
      const updated = await api.botGroupRoomMemoryWrite(
        room.id,
        memoryDraft,
        memoryDoc?.signature ?? null,
      )
      setMemoryDoc(updated)
      setMemoryDraft(updated.content)
      setMemorySaved(true)
      window.setTimeout(() => setMemorySaved(false), 1400)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setMemorySaving(false)
    }
  }

  const handleCreateGroupSchedule = async () => {
    if (creatingTask) return
    const name = newTaskName.trim()
    const prompt = newTaskPrompt.trim()
    if (!name || !prompt) {
      notifyError(zh ? '请填写任务名称和执行提示词。' : 'Enter a task name and prompt.')
      return
    }
    const [hStr, mStr] = newTaskHour.split(':')
    const hour = Math.max(0, Math.min(23, Number(hStr) || 9))
    const minute = Math.max(0, Math.min(59, Number(mStr) || 0))
    setCreatingTask(true)
    try {
      await api.scheduledTaskSave({
        name,
        prompt,
        schedule: { kind: 'daily', hour, minute },
        target: { kind: 'groupRoom', groupId: room.id, threadId },
        enabled: true,
      })
      setNewTaskName('')
      setNewTaskPrompt('')
      setNewTaskOpen(false)
      await loadMemoryAndTasks()
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setCreatingTask(false)
    }
  }

  const handleRunGroupScheduleNow = async (taskId: string) => {
    try {
      await api.scheduledTaskRunNow(taskId)
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleToggleGroupSchedule = async (task: ScheduledTask) => {
    try {
      await api.scheduledTaskSetEnabled(task.id, !task.enabled)
      await loadMemoryAndTasks()
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleDeleteGroupSchedule = async (task: ScheduledTask) => {
    const ok = await confirmDialog({
      message: zh ? `删除定时任务「${task.name}」？` : `Delete scheduled task "${task.name}"?`,
      confirmLabel: zh ? '删除' : 'Delete',
      danger: true,
    })
    if (!ok) return
    try {
      await api.scheduledTaskDelete(task.id)
      await loadMemoryAndTasks()
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const replyModeOptions = useMemo(
    () => [
      ...memberBots.map((b) => ({
        value: `bot:${b.id}`,
        label: zh ? `由 @${b.name} 主理协调` : `Lead: @${b.name}`,
      })),
      { value: 'all', label: zh ? '全员独立并行回复' : 'All members reply in parallel' },
      { value: 'mentions', label: zh ? '仅在 @点名时回复' : 'Only when @mentioned' },
    ],
    [memberBots, zh],
  )

  const unaddedLocalBots = useMemo(
    () => bots.filter((b) => !memberIds.includes(b.id)),
    [bots, memberIds],
  )

  const memoryDirty = memoryDoc ? memoryDraft !== memoryDoc.content : memoryDraft.trim().length > 0

  const toolbar = (
    <div
      className={`flex shrink-0 items-center gap-1 ${
        toolbarInTitlebar ? 'min-h-10 px-2 py-1' : 'h-[52px] border-b border-[var(--theme-surface-border)] pl-2.5 pr-3'
      }`}
      data-tauri-drag-region
    >
      <div className="custom-scrollbar flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto" data-tauri-drag-region="false">
        {SIDE_TABS.map(({ id, icon: Icon, zh: lZh, en: lEn, titleZh, titleEn }) => {
          const active = tab === id
          return (
            <button
              key={id}
              type="button"
              title={zh ? titleZh : titleEn}
              aria-pressed={active}
              onClick={() => setTab(id)}
              className={`kv-bot-ghost-hover inline-flex shrink-0 items-center gap-1 rounded-[8px] ${
                toolbarInTitlebar ? 'px-1.5 py-1 text-[12px]' : 'px-2.5 py-1.5 text-[12.5px]'
              } ${
                active
                  ? 'is-selected font-medium text-[var(--text)]'
                  : 'text-[var(--text-muted)] hover:text-[var(--text)]'
              }`}
            >
              <Icon size={toolbarInTitlebar ? 12.5 : 13.5} strokeWidth={1.8} />
              <span>{zh ? lZh : lEn}</span>
            </button>
          )
        })}
      </div>
      {!toolbarInTitlebar && (
        <div className="shrink-0" data-tauri-drag-region="false">
          <IconButton
            label={zh ? '收起群侧栏' : 'Close group panel'}
            size="sm"
            variant="ghost"
            aria-expanded={open}
            onClick={onClose}
          >
            <SidebarToggleIcon side="right" open={open} />
          </IconButton>
        </div>
      )}
    </div>
  )

  return (
    <aside
      ref={shellRef}
      aria-label={zh ? '群聊工作台' : 'Group inspector'}
      className={`chat-dock-shell relative flex min-h-0 shrink-0 flex-col overflow-hidden${open ? '' : ' is-collapsed'}`}
      style={{ ['--chat-dock-width' as string]: `${width}px` }}
      aria-hidden={!open}
    >
      {/* Left-edge drag resize handle */}
      <div
        className="absolute bottom-0 left-0 top-0 z-20 w-[6px] cursor-col-resize"
        onPointerDown={handleResizeStart}
      />

      {toolbarInTitlebar ? (open && toolbarHost && createPortal(toolbar, toolbarHost)) : toolbar}

      <div className="custom-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto px-3.5 pb-5 pt-3">
        {tab === 'settings' && (
          <div className="flex flex-col gap-4">
            {/* Group Identity */}
            <section className="flex items-center gap-3">
              <BotGroupAvatar members={memberBots} size={40} />
              <div className="min-w-0 flex-1">
                <Input
                  value={nameDraft}
                  onChange={setNameDraft}
                  onBlur={handleSaveName}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault()
                      handleSaveName()
                    }
                  }}
                  aria-label={zh ? '群聊名称' : 'Group name'}
                  placeholder={zh ? '群聊名称' : 'Group name'}
                />
              </div>
              {savedMetaTick && (
                <span className="shrink-0 text-[11px] text-success" aria-live="polite">
                  <Check size={14} />
                </span>
              )}
            </section>

            {/* Instructions */}
            <section className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label className="text-[12px] font-medium text-[var(--text-muted)]">
                  {zh ? '群目标与协作规范' : 'Group Instructions'}
                </label>
                {savingMeta && <Loader2 size={12} className="animate-spin text-[var(--text-muted)]" />}
              </div>
              <TextArea
                value={instructionsDraft}
                onChange={setInstructionsDraft}
                onBlur={handleSaveInstructions}
                rows={3}
                maxRows={7}
                placeholder={
                  zh
                    ? '描述本群的目标、成员分工约定或固定输出要求（失焦自动保存）…'
                    : 'Describe group purpose, member roles, or output conventions (auto-saved on blur)…'
                }
                aria-label={zh ? '群目标与协作规范' : 'Group instructions'}
              />
            </section>

            {/* Default Reply Mode */}
            <section className="space-y-1.5">
              <span className="block text-[12px] font-medium text-[var(--text-muted)]">
                {zh ? '默认回复路由' : 'Default Reply Mode'}
              </span>
              <Select
                size="sm"
                value={encodeReplyMode(room.replyMode)}
                onChange={(val) => {
                  const next = decodeReplyMode(val, memberIds)
                  void commitRoomUpdate({
                    groupId: room.id,
                    revision: room.revision,
                    replyMode: next,
                  })
                }}
                options={replyModeOptions}
                ariaLabel={zh ? '默认回复路由' : 'Default reply mode'}
              />
            </section>

            {/* Authorized Folders */}
            <section className="space-y-2">
              <div className="flex items-center justify-between gap-2">
                <div>
                  <span className="block text-[12px] font-medium text-[var(--text-muted)]">
                    {zh ? '群授权工作目录' : 'Authorized Folders'}
                  </span>
                  <span className="block text-[11px] text-[var(--text-faint,var(--text-muted))]">
                    {zh
                      ? '仅对本群席位放行（附加目录），不泄露给成员主对话'
                      : 'Scoped to this group seats only, never leaked to Home Chat'}
                  </span>
                </div>
                {canEditFolders && (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={savingMeta || folders.length >= MAX_GROUP_FOLDERS}
                    onClick={() => {
                      if (canPickNativeFolder) void handlePickFolder()
                      else setShowFolderInput((v) => !v)
                    }}
                  >
                    <FolderPlus size={13.5} />
                    {zh ? '添加目录' : 'Add folder'}
                  </Button>
                )}
              </div>

              {folders.length > 0 ? (
                <div className="space-y-1">
                  {folders.map((folder) => (
                    <div
                      key={folder}
                      className="flex items-center gap-2 rounded-lg border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-1.5 text-[12px]"
                    >
                      <FolderOpen size={13.5} className="shrink-0 text-[var(--text-muted)]" />
                      <span className="min-w-0 flex-1 truncate font-mono text-[11.5px] text-[var(--text)]" title={folder}>
                        {folder}
                      </span>
                      {canEditFolders && (
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? `移除目录 ${folder}` : `Remove folder ${folder}`}
                          onClick={() => void handleRemoveFolder(folder)}
                        >
                          <X size={12} />
                        </IconButton>
                      )}
                    </div>
                  ))}
                </div>
              ) : (
                <p className="rounded-lg border border-dashed border-[var(--divider)] px-3 py-2 text-[11.5px] text-[var(--text-muted)]">
                  {zh ? '暂未绑定额外工作目录' : 'No extra folders authorized yet'}
                </p>
              )}

              {canEditFolders && !canPickNativeFolder && showFolderInput && (
                <div className="flex items-center gap-1.5">
                  <div className="min-w-0 flex-1">
                    <Input
                      mono
                      autoFocus
                      value={folderInput}
                      onChange={setFolderInput}
                      placeholder={zh ? '输入宿主机绝对目录路径…' : 'Absolute host folder path…'}
                      aria-label={zh ? '添加目录路径' : 'Add folder path'}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter') {
                          e.preventDefault()
                          void handleAddFolderPath(folderInput)
                        } else if (e.key === 'Escape') {
                          setShowFolderInput(false)
                        }
                      }}
                    />
                  </div>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={!folderInput.trim() || savingMeta}
                    onClick={() => void handleAddFolderPath(folderInput)}
                  >
                    <Plus size={13} />
                  </Button>
                </div>
              )}

              {!canEditFolders && (
                <p className="text-[11px] text-[var(--text-muted)]">
                  {zh
                    ? '当前远程会话档位不支持修改群授权目录（需要完全访问设备权限）。'
                    : 'Current remote session tier cannot modify authorized folders (requires OwnerFullDevice).'}
                </p>
              )}
            </section>

            {/* Isolated Memory Toggle */}
            <section className="flex items-start justify-between gap-3 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-3 py-2.5">
              <div className="min-w-0 flex-1">
                <div className="text-[12.5px] font-medium text-[var(--text)]">
                  {zh ? '群独立记忆隔离' : 'Isolated Group Memory'}
                </div>
                <p className="mt-0.5 text-[11px] leading-relaxed text-[var(--text-muted)]">
                  {zh
                    ? '开启后本群共享决策写入 GROUP_MEMORY.md，不混入成员个人全局记忆。'
                    : 'Shared group decisions stay in GROUP_MEMORY.md without polluting member global memory.'}
                </p>
              </div>
              <div className="pt-0.5">
                <Toggle
                  ariaLabel={zh ? '群独立记忆隔离' : 'Isolated group memory'}
                  checked={isolatedMemory}
                  onChange={(checked) =>
                    void commitRoomUpdate({
                      groupId: room.id,
                      revision: room.revision,
                      isolatedMemory: checked,
                    })
                  }
                />
              </div>
            </section>

            {/* Members Section */}
            <section className="space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[12px] font-medium text-[var(--text-muted)]">
                  {zh
                    ? `群成员 (${room.members.length + remoteMembers.length})`
                    : `Members (${room.members.length + remoteMembers.length})`}
                </span>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => setAddMemberOpen((v) => !v)}
                >
                  <UserPlus size={13.5} />
                  {addMemberOpen ? (zh ? '完成' : 'Done') : (zh ? '添加成员' : 'Add')}
                </Button>
              </div>

              <div className="space-y-1.5">
                {room.members.map((seat) => {
                  const bot = botById.get(seat.botId)
                  const isLead = room.replyMode.kind === 'bot' && room.replyMode.botId === seat.botId
                  const live = liveByConversationId.get(seat.conversationId)
                  const isWaiting = waitingConversationIds.has(seat.conversationId)
                  const rtBadge = formatBotRuntimeBadge(bot, defaultAgentRuntime, zh)

                  return (
                    <div
                      key={seat.botId}
                      className="flex items-start gap-2.5 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-2"
                    >
                      <span className="relative mt-0.5 shrink-0">
                        {bot && (
                          <BotAvatar
                            avatar={bot.avatar}
                            color={bot.color}
                            size={26}
                            paused={bot.paused}
                            roundedFull
                          />
                        )}
                        {isWaiting ? (
                          <span className="kv-bot-wait-dot" />
                        ) : live?.running ? (
                          <span className="kv-bot-run-dot" />
                        ) : null}
                      </span>

                      <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="truncate text-[12.5px] font-medium text-[var(--text)]">
                            {bot?.name ?? seat.botId}
                          </span>
                          {isLead && (
                            <span className="inline-flex items-center gap-0.5 rounded bg-[color-mix(in_srgb,var(--accent)_12%,transparent)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)]">
                              <Crown size={10} />
                              {zh ? '主理' : 'Lead'}
                            </span>
                          )}
                          <span className="truncate rounded bg-[color-mix(in_srgb,var(--text)_6%,transparent)] px-1.5 py-0.5 text-[10px] text-[var(--text-muted)]">
                            {rtBadge}
                          </span>
                          {bot?.paused && (
                            <span className="rounded bg-warning/15 px-1.5 py-0.5 text-[10px] text-warning">
                              {zh ? '暂停' : 'Paused'}
                            </span>
                          )}
                        </div>
                        {bot?.soulSummary && (
                          <p className="mt-0.5 line-clamp-2 text-[11px] leading-snug text-[var(--text-muted)]">
                            {bot.soulSummary}
                          </p>
                        )}
                        <div className="mt-1.5 flex flex-wrap items-center justify-between gap-1">
                          <div className="flex flex-wrap items-center gap-1">
                            <Button
                              size="sm"
                              variant="ghost"
                              onClick={() => onMentionMember(bot?.name ?? seat.botId)}
                            >
                              <AtSign size={11.5} />
                              {zh ? '点名' : 'Mention'}
                            </Button>
                            {!isLead && (
                              <Button
                                size="sm"
                                variant="ghost"
                                onClick={() =>
                                  void commitRoomUpdate({
                                    groupId: room.id,
                                    revision: room.revision,
                                    replyMode: { kind: 'bot', botId: seat.botId },
                                  })
                                }
                              >
                                <Crown size={11.5} />
                                {zh ? '设为主理' : 'Set Lead'}
                              </Button>
                            )}
                          </div>
                          <div className="flex shrink-0 items-center gap-0.5">
                            {bot && (
                              <IconButton
                                size="xs"
                                variant="ghost"
                                label={zh ? `打开 ${bot.name} 主对话` : `Open ${bot.name} Home Chat`}
                                onClick={() => onOpenBotHome(bot)}
                              >
                                <ArrowUpRight size={12.5} />
                              </IconButton>
                            )}
                            {(room.members.length > 2 || (room.members.length > 1 && remoteMembers.length > 0)) && (
                              <span className="ml-0.5 border-l border-[var(--divider)] pl-1">
                                <IconButton
                                  size="xs"
                                  variant="danger"
                                  label={zh ? `移出 ${bot?.name ?? seat.botId}` : `Remove ${bot?.name ?? seat.botId}`}
                                  onClick={() => void handleRemoveLocalMember(seat.botId)}
                                >
                                  <UserMinus size={12.5} />
                                </IconButton>
                              </span>
                            )}
                          </div>
                        </div>
                      </div>
                    </div>
                  )
                })}

                {/* Remote Federated Members (P4) */}
                {remoteMembers.map((rm) => (
                  <div
                    key={rm.memberKey}
                    className="flex items-start gap-2.5 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-2"
                  >
                    <span className="mt-0.5 shrink-0">
                      <BotAvatar
                        avatar={rm.avatar ?? { kind: 'mascot', id: 'seahorse' }}
                        color={rm.color ?? undefined}
                        size={26}
                        roundedFull
                      />
                    </span>
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="truncate text-[12.5px] font-medium text-[var(--text)]">
                          {rm.botName}
                        </span>
                        <span className="inline-flex items-center gap-1 rounded bg-[color-mix(in_srgb,var(--accent)_10%,transparent)] px-1.5 py-0.5 text-[10px] text-[var(--accent)]">
                          <Globe size={10} />
                          {rm.environmentLabel || rm.environmentId}
                        </span>
                      </div>
                      {rm.soulSummary && (
                        <p className="mt-0.5 line-clamp-2 text-[11px] text-[var(--text-muted)]">
                          {rm.soulSummary}
                        </p>
                      )}
                      <div className="mt-1 flex items-center justify-between gap-1">
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => onMentionMember(rm.botName)}
                        >
                          <AtSign size={11.5} />
                          {zh ? '点名' : 'Mention'}
                        </Button>
                        <IconButton
                          size="xs"
                          variant="danger"
                          label={zh ? `移出远端成员 ${rm.botName}` : `Remove remote ${rm.botName}`}
                          onClick={() => void handleRemoveRemoteMember(rm.memberKey)}
                        >
                          <UserMinus size={12.5} />
                        </IconButton>
                      </div>
                    </div>
                  </div>
                ))}
              </div>

              {/* Inline Add Member Picker (Local + Paired Remote Bots) */}
              {addMemberOpen && (
                <div className="space-y-2 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] p-2.5">
                  <div className="text-[11.5px] font-medium text-[var(--text-muted)]">
                    {zh ? '本机数字员工' : 'Local Bots'}
                  </div>
                  {unaddedLocalBots.length === 0 ? (
                    <p className="text-[11.5px] text-[var(--text-muted)]">
                      {zh ? '所有本机 Bot 已在群内' : 'All local Bots are already in this group'}
                    </p>
                  ) : (
                    <div className="space-y-1">
                      {unaddedLocalBots.map((bot) => (
                        <button
                          key={bot.id}
                          type="button"
                          onClick={() => void handleAddLocalMember(bot)}
                          className="kv-bot-ghost-hover flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left text-[12px]"
                        >
                          <BotAvatar avatar={bot.avatar} color={bot.color} size={20} roundedFull />
                          <span className="min-w-0 flex-1 truncate font-medium text-[var(--text)]">
                            {bot.name}
                          </span>
                          <Plus size={13} className="shrink-0 text-[var(--text-muted)]" />
                        </button>
                      ))}
                    </div>
                  )}

                  {(loadingPeers || peerEnvs.some((e) => e.bots.length > 0)) && (
                    <div className="border-t border-[var(--divider)] pt-2">
                      <div className="mb-1 flex items-center gap-1.5 text-[11.5px] font-medium text-[var(--text-muted)]">
                        <Globe size={12} />
                        <span>{zh ? '已连接远端设备 Bot' : 'Paired Remote Bots'}</span>
                        {loadingPeers && <Loader2 size={11} className="animate-spin" />}
                      </div>
                      {peerEnvs.map((env) =>
                        env.bots.map((entry) => {
                          const key = `remote:${env.environmentId}:${entry.id}`
                          const already = remoteMembers.some((rm) => rm.memberKey === key)
                          if (already) return null
                          return (
                            <button
                              key={key}
                              type="button"
                              onClick={() => void handleAddRemoteMember(env, entry)}
                              className="kv-bot-ghost-hover flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left text-[12px]"
                            >
                              <BotAvatar
                                avatar={entry.avatar ?? { kind: 'mascot', id: 'seahorse' }}
                                color={entry.color ?? undefined}
                                size={20}
                                roundedFull
                              />
                              <span className="min-w-0 flex-1 truncate font-medium text-[var(--text)]">
                                {entry.name}
                              </span>
                              <span className="shrink-0 text-[10.5px] text-[var(--text-muted)]">
                                {env.label}
                              </span>
                              <Plus size={13} className="shrink-0 text-[var(--text-muted)]" />
                            </button>
                          )
                        }),
                      )}
                    </div>
                  )}
                </div>
              )}
            </section>
          </div>
        )}

        {tab === 'files' && (
          <div className="flex flex-col gap-4">
            {/* Rendered HTML Pages */}
            <section className="space-y-2">
              <div className="flex items-center justify-between">
                <span className="text-[12px] font-medium text-[var(--text-muted)]">
                  {zh ? `页面产出 (${groupHtmlPages.length})` : `Rendered Pages (${groupHtmlPages.length})`}
                </span>
              </div>
              {groupHtmlPages.length === 0 ? (
                <p className="rounded-lg border border-dashed border-[var(--divider)] px-3 py-4 text-center text-[12px] text-[var(--text-muted)]">
                  {zh ? '成员发布 html_render 页面后会汇总在这里' : 'Published html_render pages will appear here'}
                </p>
              ) : (
                <div className="space-y-1.5">
                  {groupHtmlPages.map((p) => (
                    <div
                      key={p.key}
                      className="flex items-center gap-2.5 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-2"
                    >
                      <LayoutDashboard size={15} className="shrink-0 text-[var(--accent)]" />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-[12.5px] font-medium text-[var(--text)]">
                          {p.title}
                        </div>
                        <div className="truncate text-[11px] text-[var(--text-muted)]">
                          {p.botName}
                        </div>
                      </div>
                      {onJumpToMessage && (
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? '定位到消息' : 'Jump to message'}
                          onClick={() => onJumpToMessage(p.messageId)}
                        >
                          <ArrowUpRight size={13} />
                        </IconButton>
                      )}
                      {envView.primaryLocal && !isRemoteWebSession() && (
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? '在浏览器打开' : 'Open in browser'}
                          onClick={() =>
                            void api.openHtmlRender(p.conversationId, p.attachmentId, '').catch((err) => {
                              notifyError(botErrorMessage(err))
                            })
                          }
                        >
                          <ExternalLink size={12.5} />
                        </IconButton>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </section>

            {/* Attachments */}
            <section className="space-y-2">
              <span className="block text-[12px] font-medium text-[var(--text-muted)]">
                {zh ? `群文件与图片 (${groupAttachments.length})` : `Attachments (${groupAttachments.length})`}
              </span>
              {groupAttachments.length === 0 ? (
                <p className="rounded-lg border border-dashed border-[var(--divider)] px-3 py-4 text-center text-[12px] text-[var(--text-muted)]">
                  {zh ? '群内发送的图片与文件附件会汇总在这里' : 'Images and files sent in this group will appear here'}
                </p>
              ) : (
                <div className="space-y-1.5">
                  {groupAttachments.map(({ messageId, attachment }) => (
                    <div
                      key={`${messageId}:${attachment.id}`}
                      className="flex items-center gap-2.5 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-2"
                    >
                      <Files size={14} className="shrink-0 text-[var(--text-muted)]" />
                      <button
                        type="button"
                        onClick={() => void openAttachment(attachment, null)}
                        className="min-w-0 flex-1 text-left"
                        title={attachment.path}
                      >
                        <div className="truncate text-[12.5px] font-medium text-[var(--text)]">
                          {attachment.name.replace(/^paste-[0-9a-f-]{8,}-/i, '')}
                        </div>
                        <div className="truncate text-[11px] text-[var(--text-muted)]">
                          {attachment.type === 'image' ? (zh ? '图片' : 'Image') : (zh ? '文件' : 'File')}
                        </div>
                      </button>
                      {onJumpToMessage && (
                        <IconButton
                          size="xs"
                          variant="ghost"
                          label={zh ? '定位到消息' : 'Jump to message'}
                          onClick={() => onJumpToMessage(messageId)}
                        >
                          <ArrowUpRight size={13} />
                        </IconButton>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </section>
          </div>
        )}

        {tab === 'memory' && (
          <div className="flex flex-col gap-4">
            {/* GROUP_MEMORY.md Editor */}
            <section className="space-y-2">
              <div className="flex items-center justify-between gap-2">
                <div>
                  <span className="block text-[12px] font-medium text-[var(--text-muted)]">
                    GROUP_MEMORY.md
                  </span>
                  <span className="block text-[11px] text-[var(--text-faint,var(--text-muted))]">
                    {memoryDoc
                      ? (zh ? `${memoryDoc.lineCount} 行 · 本群共享共识` : `${memoryDoc.lineCount} lines · Shared group memory`)
                      : (zh ? '本群长期共识与约定' : 'Shared long-term group memory')}
                  </span>
                </div>
                <div className="flex shrink-0 items-center gap-2">
                  {memoryDirty && !memorySaving && (
                    <span className="text-[11px] text-warning" role="status">
                      {zh ? '有未保存修改' : 'Unsaved'}
                    </span>
                  )}
                  {!memoryDirty && memorySaved && (
                    <span className="text-[11px] text-success" role="status">
                      {zh ? '已保存' : 'Saved'}
                    </span>
                  )}
                  <Button
                    size="sm"
                    variant={memoryDirty ? 'primary' : 'ghost'}
                    disabled={memorySaving || memoryLoading || !memoryDirty}
                    title={zh ? '保存群记忆 (Ctrl/Cmd+S)' : 'Save group memory (Ctrl/Cmd+S)'}
                    onClick={() => void handleSaveMemory()}
                  >
                    {memorySaved ? <Check size={13} /> : <Save size={13} />}
                    {memorySaving
                      ? (zh ? '保存中…' : 'Saving…')
                      : (zh ? '保存' : 'Save')}
                  </Button>
                </div>
              </div>
              {memoryLoading ? (
                <div className="flex items-center gap-2 py-4 text-[12px] text-[var(--text-muted)]">
                  <Loader2 size={14} className="animate-spin" />
                  {zh ? '正在读取群记忆…' : 'Loading group memory…'}
                </div>
              ) : (
                <TextArea
                  value={memoryDraft}
                  onChange={setMemoryDraft}
                  onKeyDown={(e) => {
                    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's') {
                      e.preventDefault()
                      if (memoryDirty && !memorySaving) void handleSaveMemory()
                    }
                  }}
                  rows={8}
                  maxRows={18}
                  placeholder={
                    zh
                      ? '# 群共享记忆\n\n- 记录本群的长期架构共识、发布规范与固定分工…'
                      : '# Group Memory\n\n- Shared decisions, conventions, and standing agreements…'
                  }
                  aria-label="GROUP_MEMORY.md"
                />
              )}
            </section>

            {/* Group Scheduled Tasks */}
            <section className="space-y-2 border-t border-[var(--divider)] pt-3">
              <div className="flex items-center justify-between gap-2">
                <span className="inline-flex items-center gap-1.5 text-[12px] font-medium text-[var(--text-muted)]">
                  <Clock size={13} />
                  {zh ? `群定时任务 (${groupTasks.length})` : `Group Schedules (${groupTasks.length})`}
                </span>
                <div className="flex items-center gap-1">
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setNewTaskOpen((v) => !v)}
                  >
                    <Plus size={13} />
                    {zh ? '新建' : 'New'}
                  </Button>
                  <IconButton
                    size="xs"
                    variant="ghost"
                    label={zh ? '打开全部定时任务' : 'Open Schedules Center'}
                    onClick={() => setHash('#chat/schedules')}
                  >
                    <ArrowUpRight size={13} />
                  </IconButton>
                </div>
              </div>

              {newTaskOpen && (
                <div className="space-y-2 rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] p-2.5">
                  <Input
                    value={newTaskName}
                    onChange={setNewTaskName}
                    placeholder={zh ? '任务名称，如：每日发布巡检' : 'Task name, e.g. Daily release check'}
                    aria-label={zh ? '定时任务名称' : 'Schedule name'}
                  />
                  <TextArea
                    value={newTaskPrompt}
                    onChange={setNewTaskPrompt}
                    rows={3}
                    maxRows={6}
                    placeholder={zh ? '到点后发送进本群的指令（支持 @成员）…' : 'Prompt to post into this group (supports @mentions)…'}
                    aria-label={zh ? '定时任务指令' : 'Schedule prompt'}
                  />
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <span className="text-[11.5px] text-[var(--text-muted)]">
                        {zh ? '每天' : 'Daily at'}
                      </span>
                      <div className="w-[104px]">
                        <Input
                          type="time"
                          value={newTaskHour}
                          onChange={setNewTaskHour}
                          aria-label={zh ? '每天执行时间' : 'Daily time'}
                        />
                      </div>
                    </div>
                    <div className="flex items-center gap-1">
                      <Button size="sm" variant="ghost" onClick={() => setNewTaskOpen(false)}>
                        {zh ? '取消' : 'Cancel'}
                      </Button>
                      <Button
                        size="sm"
                        variant="primary"
                        disabled={creatingTask || !newTaskName.trim() || !newTaskPrompt.trim()}
                        onClick={() => void handleCreateGroupSchedule()}
                      >
                        {creatingTask ? (zh ? '保存中…' : 'Saving…') : (zh ? '创建' : 'Create')}
                      </Button>
                    </div>
                  </div>
                </div>
              )}

              {tasksLoading ? (
                <div className="flex items-center gap-2 py-2 text-[12px] text-[var(--text-muted)]">
                  <Loader2 size={13} className="animate-spin" />
                  {zh ? '加载定时任务…' : 'Loading schedules…'}
                </div>
              ) : groupTasks.length === 0 ? (
                <p className="rounded-lg border border-dashed border-[var(--divider)] px-3 py-3 text-center text-[11.5px] text-[var(--text-muted)]">
                  {zh ? '暂无绑定本群的定时任务' : 'No scheduled tasks bound to this group'}
                </p>
              ) : (
                <div className="space-y-1.5">
                  {groupTasks.map((task) => (
                    <div
                      key={task.id}
                      className="rounded-xl border border-[var(--divider)] bg-[var(--theme-surface)] px-2.5 py-2"
                    >
                      <div className="flex items-center justify-between gap-2">
                        <button
                          type="button"
                          onClick={() => setHash(`#chat/schedules/${encodeURIComponent(task.id)}`)}
                          className="min-w-0 flex-1 truncate text-left text-[12.5px] font-medium text-[var(--text)] hover:underline"
                        >
                          {task.name}
                        </button>
                        <div className="flex shrink-0 items-center gap-1">
                          <IconButton
                            size="xs"
                            variant="ghost"
                            label={zh ? '立即运行' : 'Run now'}
                            onClick={() => void handleRunGroupScheduleNow(task.id)}
                          >
                            <Play size={11.5} />
                          </IconButton>
                          <Toggle
                            ariaLabel={zh ? `启停定时任务 ${task.name}` : `Toggle ${task.name}`}
                            checked={task.enabled}
                            onChange={() => void handleToggleGroupSchedule(task)}
                          />
                          <IconButton
                            size="xs"
                            variant="ghost"
                            label={zh ? '删除任务' : 'Delete task'}
                            onClick={() => void handleDeleteGroupSchedule(task)}
                          >
                            <Trash2 size={11.5} />
                          </IconButton>
                        </div>
                      </div>
                      <p className="mt-1 line-clamp-2 text-[11px] text-[var(--text-muted)]">
                        {task.prompt}
                      </p>
                    </div>
                  ))}
                </div>
              )}
            </section>
          </div>
        )}
      </div>

      {/* Dedicated Non-Clipping Bottom Footer for Members & Settings tab */}
      {tab === 'settings' && (
        <div className="flex shrink-0 items-center justify-between gap-2 border-t border-[var(--theme-surface-border)] bg-[var(--theme-surface-soft)] px-3.5 py-2.5">
          <Button variant="ghost" size="sm" onClick={() => void handleArchiveToggle()}>
            {isArchived ? <ArchiveRestore size={13.5} /> : <Archive size={13.5} />}
            {isArchived
              ? (zh ? '恢复群聊' : 'Restore Group')
              : (zh ? '归档群聊' : 'Archive Group')}
          </Button>
          <Button variant="danger" size="sm" onClick={() => void handleDeleteGroup()}>
            <Trash2 size={13.5} />
            {zh ? '删除群聊…' : 'Delete…'}
          </Button>
        </div>
      )}
    </aside>
  )
}
