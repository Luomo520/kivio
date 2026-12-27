import { useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react'
import { Archive, House, MessageSquare, MessageSquarePlus, MessagesSquare, Plus, Trash2 } from 'lucide-react'
import { api, isTauriRuntime } from '../../api/tauri'
import type { BotDirectContact } from '../../api/botContracts'
import { Button, IconButton } from '../../components/Button'
import { notifyError } from '../../components/appNoticeStore'
import { confirmDialog } from '../../components/dialogQueue'
import type { Lang } from '../../components/i18n'
import { chatApi } from '../api'
import { displayConversationTitle } from '../conversationTitle'
import { useTauriEvent } from '../hooks/useTauriEvent'
import type { ConversationListItem } from '../types'
import { BotAvatar } from './BotAvatar'
import { botErrorMessage, findBotById, refreshBotsSnapshot } from './botsStore'
import { BotDirectHistoryContext } from './botDirectHistoryContext'
import {
  isRemotePeerBotId,
  resolvePeerBotVisual,
  stripRemotePeerLabelPrefix,
  usePeerBotSources,
} from './peerBotResolution'

export function BotChatsPanel({
  botId,
  active,
  currentConversationId,
  lang,
  onOpenConversation,
}: {
  botId: string
  active: boolean
  currentConversationId: string | null
  lang: Lang
  onOpenConversation?: (id: string) => void
}) {
  const zh = lang === 'zh'
  const { bots, catalog } = usePeerBotSources()
  const bot = useMemo(() => findBotById(bots, botId), [bots, botId])
  const [conversations, setConversations] = useState<ConversationListItem[]>([])
  const [creating, setCreating] = useState(false)
  const [rotatingHome, setRotatingHome] = useState(false)
  const [busyTopicId, setBusyTopicId] = useState<string | null>(null)
  const history = useContext(BotDirectHistoryContext)
  const [contacts, setContacts] = useState<BotDirectContact[]>([])
  const mountedRef = useRef(true)
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])
  const contactQuery = useRef(0)
  const listQuery = useRef(0)
  const reloadContacts = useCallback(() => {
    if (!active || !botId || !isTauriRuntime()) return
    const revision = ++contactQuery.current
    void api.botDirectContacts(botId).then(rows => {
      if (mountedRef.current && revision === contactQuery.current) setContacts(rows)
    }).catch((err) => {
      if (mountedRef.current && revision === contactQuery.current) {
        notifyError(botErrorMessage(err))
      }
    })
  }, [active, botId])
  useEffect(() => {
    if (!active || !botId || !isTauriRuntime()) return
    let disposed = false
    let cleanup: (() => void) | undefined
    void api.onBotDirectMessageChanged(() => { if (!disposed) reloadContacts() }).then(dispose => {
      if (disposed) { dispose(); return }
      cleanup = dispose
      reloadContacts()
    }).catch((err) => {
      if (!disposed) {
        notifyError(botErrorMessage(err))
        reloadContacts()
      }
    })
    return () => { disposed = true; contactQuery.current += 1; cleanup?.() }
  }, [active, botId, reloadContacts])

  const reload = useCallback(async () => {
    const seq = ++listQuery.current
    try {
      const list = await chatApi.getBotConversations(botId)
      if (mountedRef.current && seq === listQuery.current) {
        setConversations(list)
      }
    } catch (err) {
      if (mountedRef.current && seq === listQuery.current) {
        notifyError(botErrorMessage(err))
      }
    }
  }, [botId])

  useEffect(() => {
    if (!active || !botId) return
    void reload()
  }, [active, botId, reload])

  useTauriEvent(
    api.onChatConversationsChanged,
    () => {
      if (active && botId) void reload()
    },
    [active, botId, reload],
  )

  const topicChats = conversations.filter(conv => conv.id !== bot?.homeConversationId)

  const handleCreateTopic = async () => {
    if (creating || !botId) return
    setCreating(true)
    try {
      const created = await api.botsCreateTopicChat(botId)
      await reload()
      onOpenConversation?.(created.conversation.id)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setCreating(false)
    }
  }

  const handleOpenHome = async () => {
    if (!bot) return
    try {
      if (bot.homeConversationId) {
        onOpenConversation?.(bot.homeConversationId)
      } else {
        const home = await api.botsOpenHomeChat(bot.id)
        onOpenConversation?.(home.conversation.id)
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    }
  }

  const handleRotateHomeChat = async () => {
    if (!bot || rotatingHome) return
    const confirmed = await confirmDialog({
      title: zh ? '开启新主对话' : 'Start New Home Chat',
      message: zh
        ? `确定为「${bot.name}」开启全新的主对话吗？旧主对话会归档保留在历史中（不会删除）；Bot 的灵魂（SOUL.md）、长期记忆（MEMORY.md）、事项看板及绑定旧主对话的定时任务都会完整保留并自动迁移到新主对话。`
        : `Start a fresh Home Chat for "${bot.name}"? The current Home Chat will be archived in history (not deleted). Soul (SOUL.md), Memory (MEMORY.md), Items, and scheduled tasks bound to the old Home Chat will be preserved and rebound automatically.`,
      confirmLabel: zh ? '开启新主对话' : 'Start New Chat',
      cancelLabel: zh ? '取消' : 'Cancel',
    })
    if (!confirmed) return
    setRotatingHome(true)
    try {
      const created = await api.botsNewHomeChat(bot.id)
      await Promise.all([reload(), refreshBotsSnapshot()])
      onOpenConversation?.(created.conversation.id)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setRotatingHome(false)
    }
  }

  const handleArchiveTopic = async (conv: ConversationListItem) => {
    if (busyTopicId) return
    setBusyTopicId(conv.id)
    try {
      await chatApi.updateConversation(conv.id, { archived: true })
      await reload()
      if (currentConversationId === conv.id) {
        await handleOpenHome()
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setBusyTopicId(null)
    }
  }

  const handleDeleteTopic = async (conv: ConversationListItem) => {
    if (busyTopicId) return
    const title = displayConversationTitle(conv.title, conv.preview) || (zh ? '新对话' : 'New chat')
    const confirmed = await confirmDialog({
      title: zh ? '删除子话题' : 'Delete Topic',
      message: zh
        ? `确定永久删除子话题「${title}」吗？此操作无法撤销，但不会影响 Bot 的灵魂、长期记忆与其他对话。`
        : `Permanently delete topic "${title}"? This cannot be undone, while Soul, Memory, and other chats stay intact.`,
      confirmLabel: zh ? '删除' : 'Delete',
      cancelLabel: zh ? '取消' : 'Cancel',
      danger: true,
    })
    if (!confirmed) return
    setBusyTopicId(conv.id)
    try {
      await chatApi.deleteConversation(conv.id)
      await reload()
      if (currentConversationId === conv.id) {
        await handleOpenHome()
      }
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setBusyTopicId(null)
    }
  }

  const isHomeCurrent =
    Boolean(bot?.homeConversationId) && currentConversationId === bot?.homeConversationId

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <div className="custom-scrollbar min-h-0 flex-1 space-y-4 overflow-y-auto px-3.5 pb-6 pt-3">
        {/* 主对话固定置顶 */}
        <section>
          <div className="kv-bot-section-head">
            <span className="kv-bot-section-title">
              {zh ? '所属对话' : 'Chats'}
            </span>
            <Button
              size="sm"
              variant="ghost"
              disabled={creating}
              onClick={() => void handleCreateTopic()}
            >
              <Plus size={12.5} />
              <span>{zh ? '新建子话题' : 'New Topic'}</span>
            </Button>
          </div>
          <div className="kv-bot-panel-card">
            <div
              className={`kv-bot-panel-row kv-bot-panel-row--interactive gap-2 ${
                isHomeCurrent ? 'is-selected font-medium' : ''
              }`}
            >
              <button
                type="button"
                onClick={() => void handleOpenHome()}
                className="flex min-w-0 flex-1 items-center gap-2.5 text-left"
              >
                {bot ? (
                  <BotAvatar avatar={bot.avatar} color={bot.color} size={24} paused={bot.paused} />
                ) : (
                  <span className="kv-bot-icon-tile" aria-hidden="true">
                    <House size={13.5} strokeWidth={1.75} />
                  </span>
                )}
                <div className="min-w-0 flex-1">
                  <div className="truncate text-[13px] text-[var(--text)]">
                    {bot?.name || (zh ? '主对话' : 'Home Chat')}
                  </div>
                  <div className="truncate text-[11px] font-normal text-[var(--text-muted)]">
                    {zh ? '主对话 · 常驻跟进入口' : 'Home Chat'}
                  </div>
                </div>
              </button>
              <div className="flex shrink-0 items-center gap-1">
                {bot && (
                  <IconButton
                    size="xs"
                    variant="ghost"
                    disabled={rotatingHome}
                    label={zh ? '开启新主对话' : 'Start New Home Chat'}
                    onClick={() => void handleRotateHomeChat()}
                  >
                    <MessageSquarePlus size={13} strokeWidth={1.8} />
                  </IconButton>
                )}
                <span className="kv-bot-meta-chip shrink-0">{zh ? '主对话' : 'Home'}</span>
              </div>
            </div>
          </div>
        </section>

        {history && contacts.length > 0 && (
          <section>
            <div className="kv-bot-section-head">
              <span className="kv-bot-section-title">
                {zh ? `私聊联系人 · ${contacts.length}` : `Private chat contacts · ${contacts.length}`}
              </span>
            </div>
            <div className="kv-bot-panel-card kv-bot-panel-divide">
              {contacts.map(contact => {
                const localPeer = findBotById(bots, contact.botId)
                const isRemote = Boolean(contact.remote || contact.environmentId || isRemotePeerBotId(contact.botId))
                const peerVisual = resolvePeerBotVisual(bots, catalog, {
                  id: contact.botId,
                  name: contact.name,
                  environmentId: contact.environmentId,
                  remoteHint: isRemote,
                })
                const peerLabel = peerVisual?.name
                  ?? (isRemote ? stripRemotePeerLabelPrefix(contact.name).botName : contact.name)
                const peerAvatar = peerVisual?.avatar ?? contact.peerAvatar
                const peerColor = peerVisual?.color ?? contact.peerColor
                const titleHint = contact.environmentLabel
                  ? `${peerLabel} · ${contact.environmentLabel}`
                  : peerLabel
                return (
                  <button
                    key={contact.botId}
                    type="button"
                    title={zh ? `查看与「${titleHint}」的私聊记录` : `Open private chat with ${titleHint}`}
                    className="kv-bot-panel-row kv-bot-panel-row--interactive"
                    onClick={event => history.open({
                      botId,
                      peerBotId: contact.botId,
                      peerName: peerLabel,
                      ...(peerAvatar ? { peerAvatar } : {}),
                      ...(peerColor ? { peerColor } : {}),
                      ...(contact.environmentId ? { environmentId: contact.environmentId } : {}),
                      ...(contact.environmentLabel ? { environmentLabel: contact.environmentLabel } : {}),
                    }, event.currentTarget)}
                  >
                    <div className="flex min-w-0 flex-1 items-center gap-2.5">
                      <span className="inline-flex shrink-0 items-center" aria-hidden="true">
                        {peerAvatar
                          ? <BotAvatar avatar={peerAvatar} color={peerColor} size={20} paused={localPeer?.paused} />
                          : <MessagesSquare size={14} strokeWidth={1.75} className="text-[var(--text-muted)]" />}
                      </span>
                      <span className="min-w-0 flex-1 truncate text-[12.5px] text-[var(--text)]">{peerLabel}</span>
                    </div>
                    {peerAvatar && <MessagesSquare size={13} strokeWidth={1.75} className="shrink-0 text-[var(--text-faint)]" aria-hidden="true" />}
                  </button>
                )
              })}
            </div>
          </section>
        )}

        <section>
          <div className="kv-bot-section-head">
            <span className="kv-bot-section-title">
              {topicChats.length > 0
                ? zh ? `子话题 · ${topicChats.length}` : `Topics · ${topicChats.length}`
                : zh ? '子话题' : 'Topics'}
            </span>
          </div>
          {topicChats.length > 0 ? (
            <div className="kv-bot-panel-card kv-bot-panel-divide">
              {topicChats.map((conv) => {
                const selected = currentConversationId === conv.id
                const isBusy = busyTopicId === conv.id
                const title =
                  displayConversationTitle(conv.title, conv.preview) || (zh ? '新对话' : 'New chat')
                return (
                  <div
                    key={conv.id}
                    className={`kv-bot-panel-row kv-bot-panel-row--interactive group/topic gap-1.5 ${
                      selected ? 'is-selected font-medium' : ''
                    }`}
                  >
                    <button
                      type="button"
                      onClick={() => onOpenConversation?.(conv.id)}
                      className="flex min-w-0 flex-1 items-center gap-2.5 text-left"
                    >
                      <MessageSquare
                        size={13.5}
                        strokeWidth={1.75}
                        className="shrink-0 text-[var(--text-muted)]"
                      />
                      <span className="min-w-0 flex-1 truncate text-[12.5px] text-[var(--text)]">{title}</span>
                    </button>
                    <div className="flex shrink-0 items-center gap-0.5 opacity-0 transition-opacity duration-[var(--kv-dur-fast)] ease-kv-out focus-within:opacity-100 group-hover/topic:opacity-100">
                      <IconButton
                        size="xs"
                        variant="ghost"
                        disabled={isBusy}
                        label={zh ? '归档子话题' : 'Archive Topic'}
                        onClick={() => void handleArchiveTopic(conv)}
                      >
                        <Archive size={12} strokeWidth={1.75} />
                      </IconButton>
                      <IconButton
                        size="xs"
                        variant="ghost"
                        disabled={isBusy}
                        label={zh ? '删除子话题' : 'Delete Topic'}
                        onClick={() => void handleDeleteTopic(conv)}
                      >
                        <Trash2 size={12} strokeWidth={1.75} />
                      </IconButton>
                    </div>
                  </div>
                )
              })}
            </div>
          ) : (
            <div className="kv-bot-panel-card px-3 py-3">
              <p className="text-[11.5px] leading-relaxed text-[var(--text-muted)]">
                {zh
                  ? '需要把某项专项拆开聊时，可点击右上角「新建子话题」，它们共享同一份灵魂与长期记忆。'
                  : 'Create topic chats for separate workstreams sharing the same Soul & Memory.'}
              </p>
            </div>
          )}
        </section>
      </div>
    </div>
  )
}
