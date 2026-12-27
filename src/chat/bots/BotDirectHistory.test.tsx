import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { selectEnvironmentView } from '../../api/environmentView'
import { api } from '../../api/tauri'
import type { BotDirectMessage, BotDirectMessagePage, BotSummary } from '../../api/botContracts'
import { LangContext } from '../../components/i18n'
import { chatApi } from '../api'
import { draftKey, getComposerDraft, setComposerDraft } from '../composerDraft'
import { BotChatsPanel } from './BotChatsPanel'
import { BotDirectHistoryProvider, BotDirectHistorySurface, BotDirectReceipt } from './BotDirectHistory'
import { setBotsSnapshotLocal, useBotsSnapshot } from './botsStore'

let tauriActive = true

vi.mock('../../api/tauri', () => ({
  isTauriRuntime: () => tauriActive,
  api: {
    botDirectContacts: vi.fn(),
    botDirectReceivingTopics: vi.fn(),
    botDirectPage: vi.fn(),
    botDirectRetry: vi.fn(),
    botDirectRebind: vi.fn(),
    onBotDirectMessageChanged: vi.fn(),
    onChatConversationsChanged: vi.fn(async () => () => {}),
    botsOpenHomeChat: vi.fn(),
    botsCreateTopicChat: vi.fn(),
    botsGetSnapshot: vi.fn(async () => ({ bots: [] })),
    onBotsChanged: vi.fn(async () => () => {}),
  },
}))

vi.mock('../api', () => ({
  chatApi: {
    getBotConversations: vi.fn(async () => []),
  },
}))

const chiefBot: BotSummary = {
  id: 'bot_chief',
  slug: 'chief',
  name: '首席日常助理',
  avatar: { kind: 'mascot', id: 'sunbird' },
  color: '#fde68a',
  homeConversationId: 'conv_chief_home',
  runtime: { followDefault: true, agentRuntime: { kind: 'builtin' } },
  inheritGlobalL1: true,
  paused: false,
  firstRun: false,
  tidyUp: { enabled: true, every: 'night', consecutiveFailures: 0 },
  itemsStaleDays: 7,
  itemsSeenEventId: 0,
  sortOrder: 0,
  createdAt: 1700000000,
  updatedAt: 1700000100,
  homePath: '/tmp/bots/chief',
  needsYouCount: 0,
  workingCount: 0,
  waitingCount: 0,
  unseenItemActivity: false,
}

const mailBot: BotSummary = {
  ...chiefBot,
  id: 'bot_mail',
  slug: 'mail',
  name: '邮件管家',
  avatar: { kind: 'emoji', emoji: '📬' },
  color: '#bbf7d0',
  homeConversationId: 'conv_mail_home',
  sortOrder: 1,
}

function makeMessage(overrides: Partial<BotDirectMessage> & Pick<BotDirectMessage, 'messageId' | 'sequence'>): BotDirectMessage {
  return {
    threadId: overrides.messageId,
    senderBotId: chiefBot.id,
    recipientBotId: mailBot.id,
    subject: '确认注册邮件',
    body: '默认正文',
    kind: 'question',
    createdAt: 1700000200 + overrides.sequence,
    deliveryState: 'delivered',
    bindingVersion: 1,
    targetConversationId: 'conv_mail_home',
    ...overrides,
  }
}

beforeEach(() => {
  tauriActive = true
  setBotsSnapshotLocal({ bots: [chiefBot, mailBot] })
  vi.clearAllMocks()
  vi.mocked(api.onBotDirectMessageChanged).mockImplementation(async () => () => {})
})

afterEach(() => {
  setComposerDraft(draftKey('conv_chief_home'), { input: '', quotes: [], attachments: [] })
  setBotsSnapshotLocal({ bots: [] })
})

describe('BotDirectHistory & BotChatsPanel', () => {
  it('opens private history in the chat pane and restores focus after recovering delivery', async () => {
    const rows: BotDirectMessage[] = [
      makeMessage({ messageId: 'msg_1', threadId: 'msg_1', sequence: 1, body: '注册邮件到了吗？', hasReply: true }),
      makeMessage({
        messageId: 'msg_2', threadId: 'msg_1', replyTo: 'msg_1', sequence: 2,
        senderBotId: mailBot.id, recipientBotId: chiefBot.id, kind: 'answer', body: '10:34 已收到确认信。',
      }),
      makeMessage({
        messageId: 'msg_3', threadId: 'msg_3', sequence: 3, subject: '已归档周报话题',
        kind: 'handoff', body: '请更新接收话题。', deliveryState: 'needs_topic',
        error: '原接收话题已归档或删除', targetConversationId: 'conv_archived', bindingVersion: 2,
      }),
    ]
    vi.mocked(api.botDirectPage).mockImplementation(async (query) => {
      if (query.limit === 1) return { messages: rows.filter(m => m.messageId === query.messageId), hasEarlier: false, hasLater: false }
      const filtered = query.threadId ? rows.filter(m => m.threadId === query.threadId) : rows
      return { messages: structuredClone(filtered), hasEarlier: false, hasLater: false }
    })
    vi.mocked(api.botDirectReceivingTopics).mockResolvedValue([
      { id: 'conv_mail_home', title: '邮件管家', isHome: true },
      { id: 'conv_mail_inbox', title: '邮件管家 · 新收件话题', isHome: false },
    ])
    vi.mocked(api.botDirectRebind).mockImplementation(async (_botId, messageId, convId, version) => {
      const target = rows.find(m => m.messageId === messageId)
      if (!target || target.bindingVersion !== version) throw new Error('version mismatch')
      target.targetConversationId = convId
      target.bindingVersion += 1
      target.deliveryState = 'pending'
      target.error = null
    })

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home">
          <BotDirectHistorySurface>
            <BotDirectReceipt
              reference={{ messageId: 'msg_2', threadId: 'msg_1', senderBotId: mailBot.id, recipientBotId: chiefBot.id }}
              incoming
              subject="确认注册邮件"
            />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    // Quoting an incoming receipt with known subject writes structured reply label to the conversation draft
    fireEvent.click(screen.getByRole('button', { name: '引用这条私聊消息' }))
    expect(getComposerDraft(draftKey('conv_chief_home'))?.botDirectReply).toEqual({
      messageId: 'msg_2',
      label: '邮件管家 · 确认注册邮件',
    })

    const receiptBtn = screen.getByRole('button', { name: '消息来自 邮件管家' })
    receiptBtn.focus()
    fireEvent.click(receiptBtn)

    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })
    expect(await within(privateChat).findByText('10:34 已收到确认信。')).toBeVisible()
    expect(within(privateChat).queryByRole('button', { name: '查看全部往来' })).toBeNull()

    expect(screen.queryByRole('dialog')).toBeNull()

    const archivedArticle = (await within(privateChat).findByText('请更新接收话题。')).closest('article')!
    expect(privateChat.contains(document.activeElement)).toBe(true)
    expect(within(privateChat).getByText('回复 · 确认注册邮件')).toBeVisible()

    // Choosing a receiving topic focuses the Select trigger; Cancel returns focus to Choose button
    fireEvent.click(within(archivedArticle).getByRole('button', { name: '选择接收话题' }))
    const selectTrigger = await within(archivedArticle).findByRole('button', { name: '接收话题' })
    await waitFor(() => expect(selectTrigger).toHaveFocus())

    fireEvent.click(within(archivedArticle).getByRole('button', { name: '取消' }))
    expect(within(archivedArticle).getByRole('button', { name: '选择接收话题' })).toHaveFocus()

    // Re-open topic selector, explicitly choose the available topic, deliver and keep focus inside the chat pane
    fireEvent.click(within(archivedArticle).getByRole('button', { name: '选择接收话题' }))
    const reopenedSelect = await within(archivedArticle).findByRole('button', { name: '接收话题' })
    const deliverBtn = within(archivedArticle).getByRole('button', { name: '重新投递' })
    expect(deliverBtn).toBeDisabled()
    fireEvent.click(reopenedSelect)
    expect(screen.getByRole('option', { name: '主对话 · 邮件管家' })).toBeVisible()
    fireEvent.click(screen.getByRole('option', { name: '邮件管家 · 新收件话题' }))
    expect(deliverBtn).toBeEnabled()
    deliverBtn.focus()
    fireEvent.click(deliverBtn)
    await waitFor(() => expect(within(archivedArticle).getByText('等待投递')).toBeVisible())
    await waitFor(() => expect(privateChat.contains(document.activeElement)).toBe(true))

    fireEvent.click(within(privateChat).getByRole('button', { name: '关闭聊天' }))
    expect(screen.queryByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })).toBeNull()
    await waitFor(() => expect(receiptBtn).toHaveFocus())
  })

  it('shows the interruption and opens the receiving topic when a delivered turn cannot be retried', async () => {
    const openTopic = vi.fn()
    const message = makeMessage({
      messageId: 'msg_topic', sequence: 1, targetConversationId: 'conv_mail_inbox',
      roundFinished: true, error: "接收方回合已中断：Kivio stopped before recording this turn's result",
    })
    vi.mocked(api.botDirectPage).mockResolvedValue({ messages: [message], hasEarlier: false, hasLater: false })
    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home" onOpenTopic={openTopic}>
          <BotDirectHistorySurface><BotDirectReceipt reference={message} /></BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )
    expect(await screen.findByText(/接收方回合已中断/)).toBeVisible()
    expect(screen.queryByRole('button', { name: '查看并重试' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '查看往来' }))
    await screen.findByRole('button', { name: '打开接收话题' })
    expect(screen.queryByRole('button', { name: '重试' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '打开接收话题' }))
    expect(openTopic).toHaveBeenCalledWith('conv_mail_inbox', 'msg_topic')
  })

  it('shows the latest 25 messages across exchanges as new messages arrive', async () => {
    const listeners: Array<(id: string) => void> = []
    vi.mocked(api.onBotDirectMessageChanged).mockImplementation(async (cb) => {
      listeners.push(cb)
      return () => {}
    })
    vi.mocked(api.botDirectContacts).mockResolvedValue([{ botId: mailBot.id, name: '邮件管家' }])

    const liveMessages: BotDirectMessage[] = []
    vi.mocked(api.botDirectPage).mockImplementation(async (query): Promise<BotDirectMessagePage> => ({
      messages: liveMessages.slice(-(query.limit ?? 50)),
      hasEarlier: liveMessages.length > (query.limit ?? 50),
      hasLater: false,
    }))

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home">
          <BotDirectHistorySurface>
            <BotChatsPanel botId={chiefBot.id} active currentConversationId="conv_chief_home" lang="zh" />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    const contactBtn = await screen.findByRole('button', { name: '邮件管家' })
    expect(screen.getByText('私聊联系人 · 1')).toBeVisible()
    fireEvent.click(contactBtn)

    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })
    expect(await within(privateChat).findByText('暂无私聊消息。')).toBeVisible()

    // First message arrives live into empty All exchanges -> reloads automatically without contradictory empty state
    liveMessages.push(makeMessage({ messageId: 'msg_a', sequence: 1, body: '第一条实时消息', deliveryState: 'pending' }))
    await act(async () => {
      for (const fn of listeners) fn('msg_a')
    })
    expect(await within(privateChat).findByText('第一条实时消息')).toBeVisible()
    expect(within(privateChat).queryByText('暂无私聊消息。')).toBeNull()

    for (let i = 2; i <= 25; i++) {
      liveMessages.push(makeMessage({ messageId: `msg_${i}`, sequence: i, body: `历史消息 ${i}` }))
    }
    await act(async () => { for (const fn of listeners) fn('msg_25') })
    expect(within(privateChat).getAllByRole('article')).toHaveLength(25)
    expect(within(privateChat).getByText('第一条实时消息')).toBeVisible()

    liveMessages.push(makeMessage({ messageId: 'msg_26', sequence: 26, body: '最新消息' }))
    await act(async () => { for (const fn of listeners) fn('msg_26') })
    expect(within(privateChat).getAllByRole('article')).toHaveLength(25)
    expect(within(privateChat).queryByText('第一条实时消息')).toBeNull()
    expect(within(privateChat).getByText('历史消息 2')).toBeVisible()
    expect(within(privateChat).getByText('最新消息')).toBeVisible()
  })

  it('keeps an older receipt visible alongside up to 24 surrounding messages', async () => {
    const rows = Array.from({ length: 40 }, (_, i) => makeMessage({
      messageId: `msg_${i}`, sequence: i + 1, body: `往来记录 ${i}`,
    }))
    vi.mocked(api.botDirectPage).mockImplementation(async query => ({
      messages: query.messageId ? rows.slice(0, query.limit) : rows.slice(-(query.limit ?? 50)),
      hasEarlier: !query.messageId, hasLater: Boolean(query.messageId),
    }))
    render(<LangContext.Provider value="zh">
      <BotDirectHistoryProvider botId={mailBot.id} conversationId="conv_mail_home">
        <BotDirectHistorySurface>
          <BotDirectReceipt incoming reference={{ messageId: 'msg_1', threadId: 'msg_1', senderBotId: chiefBot.id, recipientBotId: mailBot.id }} />
        </BotDirectHistorySurface>
      </BotDirectHistoryProvider>
    </LangContext.Provider>)
    fireEvent.click(screen.getByRole('button', { name: '消息来自 首席日常助理' }))
    const anchor = await screen.findByText('往来记录 1')
    expect(anchor.closest('article')).toHaveAttribute('aria-current', 'true')
    expect(screen.getAllByRole('article')).toHaveLength(25)
    expect(screen.getByText('往来记录 0')).toBeVisible()
    expect(screen.queryByText('往来记录 25')).toBeNull()
  })

  it('surfaces recipient turn failures on delivered messages and allows retrying without rebinding', async () => {
    const failedTurn = makeMessage({
      messageId: 'msg_turn_err',
      sequence: 1,
      deliveryState: 'delivered',
      roundFinished: true,
      hasReply: false,
      error: 'Codex CLI 未启动',
      canRetry: true,
    })
    vi.mocked(api.botDirectPage).mockImplementation(async () => ({
      messages: [structuredClone(failedTurn)],
      hasEarlier: false,
      hasLater: false,
    }))
    vi.mocked(api.botDirectRetry).mockImplementation(async () => {
      failedTurn.error = null
      failedTurn.roundFinished = false
      failedTurn.canRetry = false
    })

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home">
          <BotDirectHistorySurface>
            <BotDirectReceipt reference={failedTurn} />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    expect(await screen.findByText('· 回合执行失败')).toBeVisible()
    expect(screen.getByText('Codex CLI 未启动')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: '查看并重试' }))

    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })
    expect(await within(privateChat).findByText(/回合执行失败 · Codex CLI 未启动/)).toBeVisible()
    fireEvent.click(within(privateChat).getByRole('button', { name: '重试' }))
    await waitFor(() => expect(api.botDirectRetry).toHaveBeenCalledWith(chiefBot.id, 'msg_turn_err'))
    await waitFor(() => expect(within(privateChat).getByText('已送达，尚无答复')).toBeVisible())
  })

  it('renders cross-device contacts with remote avatars, hides local-only recovery controls, and preserves placeholder topic titles', async () => {
    vi.mocked(api.botDirectContacts).mockResolvedValue([
      {
        botId: 'remote:env-b:bot_sre',
        name: 'Host-B · 值班 SRE 巡检员',
        remote: true,
        environmentId: 'env-b',
        environmentLabel: 'Host-B',
        peerAvatar: { kind: 'emoji', emoji: '🚨' },
        peerColor: '#d94e34',
      },
    ])
    vi.mocked(api.botDirectPage).mockResolvedValue({
      messages: [
        makeMessage({
          messageId: 'msg_remote_1',
          threadId: 'msg_remote_1',
          senderBotId: chiefBot.id,
          recipientBotId: 'remote:env-b:bot_sre',
          sequence: 1,
          body: '请回报 Host-B 磁盘水位',
          deliveryState: 'needs_topic',
          targetConversationId: 'remote_bot:abc',
          remote: true,
          environmentId: 'env-b',
          environmentLabel: 'Host-B',
        }),
      ],
      hasEarlier: false,
      hasLater: false,
    })
    vi.mocked(chatApi.getBotConversations).mockResolvedValue([
      {
        id: 'conv_topic_placeholder',
        title: '新对话',
        preview: '',
        revision: 0,
        provider_id: '',
        model: '',
        message_count: 0,
        created_at: 1,
        updated_at: 1,
      },
    ])

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home" onOpenTopic={vi.fn()}>
          <BotDirectHistorySurface>
            <BotChatsPanel botId={chiefBot.id} active currentConversationId="conv_chief_home" lang="zh" />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    // Placeholder topic title must remain "新对话", never "zh"
    expect(await screen.findByText('新对话')).toBeVisible()
    expect(screen.queryByText('zh')).toBeNull()

    // Cross-device contact displays stripped Bot name + emoji avatar and opens unified [Bot A ⇆ Bot B] view
    const remoteContactBtn = await screen.findByRole('button', { name: /值班 SRE 巡检员/ })
    expect(remoteContactBtn).toHaveTextContent('🚨')
    expect(remoteContactBtn).toHaveAttribute('title', expect.stringContaining('Host-B'))
    fireEvent.click(remoteContactBtn)

    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 值班 SRE 巡检员' })
    expect(await within(privateChat).findByText('请回报 Host-B 磁盘水位')).toBeVisible()
    // Local-only recovery and receiving-topic actions are hidden for cross-device messages
    expect(within(privateChat).queryByRole('button', { name: '选择接收话题' })).toBeNull()
    expect(within(privateChat).queryByRole('button', { name: '打开接收话题' })).toBeNull()
  })

  it('fetches bots snapshot immediately when switching to an uncached remote environment view', async () => {
    const remoteBot: BotSummary = {
      ...chiefBot,
      id: 'bot_remote_fresh',
      name: '远端新同步助手',
    }
    vi.mocked(api.botsGetSnapshot).mockResolvedValue({ bots: [remoteBot] })

    function Probe() {
      const { bots } = useBotsSnapshot()
      return <div data-testid="bot-names">{bots.map((b) => b.name).join(',')}</div>
    }

    render(<Probe />)
    expect(screen.getByTestId('bot-names')).toHaveTextContent('首席日常助理')

    act(() => {
      selectEnvironmentView('env-uncached-remote', false, {})
    })

    await waitFor(() => {
      expect(api.botsGetSnapshot).toHaveBeenCalled()
      expect(screen.getByTestId('bot-names')).toHaveTextContent('远端新同步助手')
    })

    act(() => {
      selectEnvironmentView('', true, null)
    })
  })

  it('supports earlier/later pagination, renders Markdown bodies, and quotes messages back to composer from inside the drawer', async () => {
    const allRows: BotDirectMessage[] = Array.from({ length: 6 }, (_, idx) =>
      makeMessage({
        messageId: `msg_p_${idx + 1}`,
        threadId: 'msg_p_1',
        sequence: idx + 1,
        senderBotId: idx % 2 === 0 ? chiefBot.id : mailBot.id,
        recipientBotId: idx % 2 === 0 ? mailBot.id : chiefBot.id,
        subject: idx === 0 ? '周报核对' : '周报核对',
        body: idx === 2 ? '请核对 **关键指标** 与 `latency_p99`' : `分页记录 ${idx + 1}`,
      }),
    )

    vi.mocked(api.botDirectPage).mockImplementation(async (query): Promise<BotDirectMessagePage> => {
      if (query.limit === 1) {
        return {
          messages: allRows.filter((r) => r.messageId === query.messageId),
          hasEarlier: false,
          hasLater: false,
        }
      }
      if (query.before !== undefined) {
        const earlier = allRows.filter((r) => r.sequence < query.before!)
        return { messages: earlier, hasEarlier: false, hasLater: true }
      }
      if (query.after !== undefined) {
        const later = allRows.filter((r) => r.sequence > query.after!)
        return { messages: later, hasEarlier: true, hasLater: false }
      }
      if (query.messageId === 'msg_p_3') {
        // Anchored middle page: sequences 3..4, with both earlier (1..2) and later (5..6)
        return { messages: allRows.slice(2, 4), hasEarlier: true, hasLater: true }
      }
      // Initial latest page doesn't include msg_p_3 so anchor query triggers
      return { messages: allRows.slice(4, 6), hasEarlier: true, hasLater: false }
    })

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home">
          <BotDirectHistorySurface>
            <BotDirectReceipt
              reference={{
                messageId: 'msg_p_3',
                threadId: 'msg_p_1',
                senderBotId: chiefBot.id,
                recipientBotId: mailBot.id,
              }}
              subject="周报核对"
            />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    fireEvent.click(screen.getByRole('button', { name: '已发消息给 邮件管家' }))
    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })

    // Markdown bold & inline code render as semantic formatted nodes (not raw `**` / `` ` ``)
    const boldEl = await within(privateChat).findByText('关键指标')
    expect(boldEl.closest('strong, [data-streamdown="strong"]')).not.toBeNull()
    const codeEl = within(privateChat).getByText('latency_p99')
    expect(codeEl.tagName).toBe('CODE')

    // Load earlier messages (`before: 3`)
    fireEvent.click(within(privateChat).getByRole('button', { name: '加载更早消息' }))
    expect(await within(privateChat).findByText('分页记录 1')).toBeVisible()
    expect(api.botDirectPage).toHaveBeenCalledWith(
      expect.objectContaining({ before: 3, limit: 25 }),
    )

    // Load newer messages (`after: 4`)
    fireEvent.click(within(privateChat).getByRole('button', { name: '加载更新消息' }))
    expect(await within(privateChat).findByText('分页记录 6')).toBeVisible()
    expect(api.botDirectPage).toHaveBeenCalledWith(
      expect.objectContaining({ after: 4, limit: 25 }),
    )

    // In-drawer quote/reply button writes botDirectReply into composer draft and closes the drawer
    const quoteButtons = within(privateChat).getAllByRole('button', { name: '引用并回复这条消息' })
    fireEvent.click(quoteButtons[0])
    expect(getComposerDraft(draftKey('conv_chief_home'))?.botDirectReply).toEqual({
      messageId: 'msg_p_1',
      label: '邮件管家 · 周报核对',
    })
    expect(screen.queryByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })).toBeNull()
  })

  it('preserves manually paginated earlier history when a live direct message arrives while hasLater is true', async () => {
    const listeners: Array<(id: string) => void> = []
    vi.mocked(api.onBotDirectMessageChanged).mockImplementation(async (cb) => {
      listeners.push(cb)
      return () => {}
    })

    const allRows: BotDirectMessage[] = Array.from({ length: 6 }, (_, idx) =>
      makeMessage({
        messageId: `msg_r7_${idx + 1}`,
        threadId: 'msg_r7_1',
        sequence: idx + 1,
        body: `历史节点 ${idx + 1}`,
      }),
    )

    vi.mocked(api.botDirectPage).mockImplementation(async (query): Promise<BotDirectMessagePage> => {
      if (query.limit === 1) {
        return {
          messages: allRows.filter((r) => r.messageId === query.messageId),
          hasEarlier: false,
          hasLater: false,
        }
      }
      if (query.before !== undefined) {
        return {
          messages: allRows.filter((r) => r.sequence < query.before!),
          hasEarlier: false,
          hasLater: true,
        }
      }
      if (query.messageId === 'msg_r7_3') {
        return { messages: allRows.slice(2, 4), hasEarlier: true, hasLater: true }
      }
      return { messages: allRows.slice(4, 6), hasEarlier: true, hasLater: false }
    })

    render(
      <LangContext.Provider value="zh">
        <BotDirectHistoryProvider botId={chiefBot.id} conversationId="conv_chief_home">
          <BotDirectHistorySurface>
            <BotDirectReceipt
              reference={{
                messageId: 'msg_r7_3',
                threadId: 'msg_r7_1',
                senderBotId: chiefBot.id,
                recipientBotId: mailBot.id,
              }}
            />
          </BotDirectHistorySurface>
        </BotDirectHistoryProvider>
      </LangContext.Provider>,
    )

    fireEvent.click(screen.getByRole('button', { name: '已发消息给 邮件管家' }))
    const privateChat = await screen.findByRole('region', { name: '首席日常助理 ⇄ 邮件管家' })
    expect(await within(privateChat).findByText('历史节点 3')).toBeVisible()

    // Load earlier page while `hasLater` remains true
    fireEvent.click(within(privateChat).getByRole('button', { name: '加载更早消息' }))
    expect(await within(privateChat).findByText('历史节点 1')).toBeVisible()

    // A brand-new message arrives at the tail -> must NOT reset/discard the earlier window!
    allRows.push(makeMessage({ messageId: 'msg_r7_7', threadId: 'msg_r7_7', sequence: 7, body: '尾部新消息' }))
    await act(async () => {
      for (const fn of listeners) fn('msg_r7_7')
    })

    expect(within(privateChat).getByText('历史节点 1')).toBeVisible()
    expect(within(privateChat).getByText('历史节点 3')).toBeVisible()
    expect(within(privateChat).getByRole('button', { name: '加载更新消息' })).toBeVisible()
  })
})
