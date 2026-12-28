import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '../../../api/tauri'
import type { BotGroupRoom, BotGroupTranscriptPage, BotSummary } from '../../../api/botContracts'
import { chatApi } from '../../api'
import { resetComposerDraftsForTests } from '../../composerDraft'
import { createRunInteractionInbox } from '../../runInteractionInbox'
import { setBotsSnapshotLocal } from '../botsStore'
import { BotGroupRoomView } from './BotGroupRoomView'
import {
  BotGroupInteractionInboxContext,
  resolveEffectiveBotRuntime,
} from './useBotGroupSeatLive'

vi.mock('../../../api/tauri', () => ({
  isTauriRuntime: () => true,
  api: {
    botGroupRoomPage: vi.fn(),
    botGroupRoomSend: vi.fn(),
    botGroupRoomStop: vi.fn(),
    botGroupRoomContinue: vi.fn(async () => {}),
    botGroupRoomRetryTurn: vi.fn(),
    botGroupRoomReassignTurn: vi.fn(),
    botGroupRoomArchive: vi.fn(),
    botGroupRoomMarkRead: vi.fn(async () => ROOM),
    botGroupRoomMemoryRead: vi.fn(async () => ({
      content: '# Group Memory\n- Use SQLite WAL',
      signature: 'sig_1',
      lineCount: 2,
    })),
    botGroupRoomMemoryWrite: vi.fn(async (_groupId: string, content: string) => ({
      content,
      signature: 'sig_2',
      lineCount: content.split('\n').length,
    })),
    botGroupRoomUpdate: vi.fn(),
    botGroupRoomCreate: vi.fn(),
    botGroupRoomDelete: vi.fn(),
    botGroupRoomsReorder: vi.fn(),
    botGroupThreadCreate: vi.fn(),
    botGroupThreadFork: vi.fn(),
    botGroupThreadRename: vi.fn(),
    botGroupThreadDelete: vi.fn(),
    botGroupRoomSendFromChat: vi.fn(),
    automationPeerBots: vi.fn(async () => ({ environments: [] })),
    scheduledTasksSnapshot: vi.fn(async () => ({ tasks: [], liveRuns: [] })),
    scheduledTaskSave: vi.fn(),
    onBotGroupRoomChanged: vi.fn(async () => () => {}),
    onBotsChanged: vi.fn(async () => () => {}),
    botsGetSnapshot: vi.fn(async () => ({ bots: [], groupRooms: [] })),
    botsOpenHomeChat: vi.fn(),
    botsUpdate: vi.fn(),
    chatConfirmToolCall: vi.fn(async () => {}),
    chatRespondSessionConsent: vi.fn(async () => {}),
    htmlRenderUrl: vi.fn((convId: string, attachmentId: string) => `https://preview.local/${convId}/${attachmentId}`),
    openHtmlRender: vi.fn(async () => {}),
  },
}))

vi.mock('../../../api/chatProtocol', () => ({
  subscribeChatProtocol: vi.fn(async () => () => {}),
  syncChatProtocol: vi.fn(async () => undefined),
}))

vi.mock('../../../api/settingsCache', () => ({
  getSettingsCached: vi.fn(async () => ({
    chat: {
      defaultAgentRuntime: {
        kind: 'external',
        externalAgentId: 'codex',
        externalModel: 'gpt-5',
      },
    },
  })),
  subscribeSettings: vi.fn(() => () => {}),
}))

vi.mock('../../api', () => ({
  chatApi: {
    getConversation: vi.fn(async () => ({ id: 'conv_bgs_a', messages: [] })),
    setAgentRuntime: vi.fn(async () => ({})),
  },
}))

const BOTS: BotSummary[] = [
  {
    id: 'bot_a',
    name: '墨墨',
    slug: 'momo',
    avatar: { kind: 'mascot', id: 'seahorse' },
    color: '#1d6bf0',
    homePath: '/tmp/bot_a',
    homeConversationId: 'conv_home_a',
    soulSummary: '架构设计',
    paused: false,
    firstRun: false,
    tidyUp: { enabled: true, every: 'night', consecutiveFailures: 0 },
    itemsStaleDays: 7,
    sortOrder: 0,
    runtime: {
      followDefault: true,
      agentRuntime: { kind: 'builtin' },
    },
    inheritGlobalL1: false,
    knowledgeBaseIds: [],
    workingCount: 0,
    waitingCount: 0,
    needsYouCount: 0,
    runningCount: 0,
    itemsLastEventId: 0,
    itemsSeenEventId: 0,
    unseenItemActivity: false,
    createdAt: 1000,
    updatedAt: 1000,
  },
  {
    id: 'bot_b',
    name: '方团',
    slug: 'fangtuan',
    avatar: { kind: 'mascot', id: 'owl' },
    color: '#6d48e5',
    homePath: '/tmp/bot_b',
    homeConversationId: 'conv_home_b',
    soulSummary: '代码审查',
    paused: false,
    firstRun: false,
    tidyUp: { enabled: true, every: 'night', consecutiveFailures: 0 },
    itemsStaleDays: 7,
    sortOrder: 1,
    runtime: {
      followDefault: true,
      agentRuntime: { kind: 'builtin' },
    },
    inheritGlobalL1: false,
    knowledgeBaseIds: [],
    workingCount: 0,
    waitingCount: 0,
    needsYouCount: 0,
    runningCount: 0,
    itemsLastEventId: 0,
    itemsSeenEventId: 0,
    unseenItemActivity: false,
    createdAt: 1001,
    updatedAt: 1001,
  },
]

const ROOM: BotGroupRoom = {
  id: 'bgr_room1',
  name: '架构与审查群',
  revision: 3,
  sidebarOrder: 0,
  replyMode: { kind: 'all' },
  members: [
    { botId: 'bot_a', conversationId: 'conv_bgs_a', stoppedThroughSequence: 0 },
    { botId: 'bot_b', conversationId: 'conv_bgs_b', stoppedThroughSequence: 0 },
  ],
  threads: [
    {
      id: 'bgt_sub1',
      title: '性能优化专题',
      createdAt: 1500,
      members: [
        { botId: 'bot_a', conversationId: 'conv_bgs_sub_a', stoppedThroughSequence: 0 },
        { botId: 'bot_b', conversationId: 'conv_bgs_sub_b', stoppedThroughSequence: 0 },
      ],
    },
  ],
  createdAt: 1000,
  updatedAt: 2000,
}

const PAGE: BotGroupTranscriptPage = {
  room: ROOM,
  hasEarlier: false,
  messages: [
    {
      sequence: 1,
      id: 'bgm_1',
      groupId: 'bgr_room1',
      threadId: null,
      author: { kind: 'owner' },
      kind: { type: 'owner_post' },
      text: '大家一起评估一下新的群聊存储结构',
      rootRequestId: 'bgm_1',
      rootSequence: 1,
      hop: 0,
      createdAt: 2000,
      turns: [
        {
          operationId: 'bgt_op_1',
          messageId: 'bgm_1',
          botId: 'bot_a',
          botName: '墨墨',
          avatar: { kind: 'mascot', id: 'seahorse' },
          color: '#1d6bf0',
          conversationId: 'conv_bgs_a',
          status: 'completed',
          reply: '建议将群消息与成员席位回合拆表存储，请方团帮忙审查索引。',
          quiet: false,
          durationMs: 1200,
          createdAt: 2000,
          completedAt: 3200,
        },
        {
          operationId: 'bgt_op_2',
          messageId: 'bgm_1',
          botId: 'bot_b',
          botName: '方团',
          avatar: { kind: 'mascot', id: 'owl' },
          color: '#6d48e5',
          conversationId: 'conv_bgs_b',
          status: 'completed',
          reply: null,
          quiet: true,
          durationMs: 400,
          createdAt: 2000,
          completedAt: 2400,
        },
      ],
    },
    {
      sequence: 2,
      id: 'bgm_fuse_1',
      groupId: 'bgr_room1',
      threadId: null,
      author: { kind: 'bot', id: 'bot_a', name: '墨墨' },
      kind: {
        type: 'auto_hop_paused',
        from_bot_id: 'bot_a',
        from_bot_name: '墨墨',
        paused_bot_ids: ['bot_b'],
        paused_bot_names: ['方团'],
        hop_count: 6,
        resumed: false,
      },
      text: '',
      rootRequestId: 'bgm_1',
      rootSequence: 1,
      hop: 6,
      createdAt: 3500,
      turns: [],
    },
  ],
}

describe('BotGroupRoomView', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    resetComposerDraftsForTests()
    window.location.hash = '#chat/groups/bgr_room1'
    setBotsSnapshotLocal({ bots: BOTS, groupRooms: [ROOM] })
    vi.mocked(api.botGroupRoomPage).mockResolvedValue(PAGE)
    vi.mocked(api.botGroupRoomMarkRead).mockResolvedValue(ROOM)
    vi.mocked(chatApi.getConversation).mockResolvedValue({
      id: 'conv_bgs_a',
      messages: [],
    } as never)
  })

  afterEach(() => {
    resetComposerDraftsForTests()
  })

  it('renders room messages, quiet NO_REPLY footnote, and 6-hop safety fuse continue button', async () => {
    render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    expect(await screen.findByText('大家一起评估一下新的群聊存储结构')).toBeInTheDocument()
    expect(screen.getByText(/建议将群消息与成员席位回合拆表存储/)).toBeInTheDocument()
    // Quiet NO_REPLY turn renders compact acknowledgement instead of empty bubble
    expect(screen.getByText('方团 已阅 · 无需补充')).toBeInTheDocument()

    // 6-hop safety fuse card & Continue action
    const continueBtn = screen.getByRole('button', { name: '继续协作' })
    fireEvent.click(continueBtn)
    await waitFor(() => {
      expect(api.botGroupRoomContinue).toHaveBeenCalledWith('bgr_room1', 'bgm_fuse_1')
    })
  })

  it('sends a new group message with revision and optimistic append', async () => {
    vi.mocked(api.botGroupRoomSend).mockResolvedValue({
      sequence: 3,
      id: 'bgm_new',
      groupId: 'bgr_room1',
      threadId: null,
      author: { kind: 'owner' },
      kind: { type: 'owner_post' },
      text: '@方团 请重点检查外键级联删除',
      rootRequestId: 'bgm_new',
      rootSequence: 3,
      hop: 0,
      createdAt: 4000,
      turns: [],
    })

    render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    await screen.findByText('大家一起评估一下新的群聊存储结构')

    const textarea = screen.getByPlaceholderText(/在「架构与审查群」发消息/)
    fireEvent.change(textarea, { target: { value: '@方团 请重点检查外键级联删除' } })
    fireEvent.click(screen.getByRole('button', { name: '发送' }))

    await waitFor(() => {
      expect(api.botGroupRoomSend).toHaveBeenCalledWith(
        expect.objectContaining({
          groupId: 'bgr_room1',
          threadId: null,
          revision: 3,
          text: '@方团 请重点检查外键级联删除',
        }),
      )
    })
  })

  it('surfaces pre-existing pending approvals from shared RunInteractionInbox and resolves followDefault external runtime', async () => {
    const confirmTool = vi.fn(async () => {})
    const respondConsent = vi.fn(async () => {})
    const sharedInbox = createRunInteractionInbox({ confirmTool, respondConsent })

    // Simulate a background approval arriving BEFORE the user opened BotGroupRoomView
    sharedInbox.observe({ kind: 'runStarted', conversationId: 'conv_bgs_a', runId: 'run_bg_1' })
    sharedInbox.observe({
      kind: 'toolRequested',
      payload: {
        conversationId: 'conv_bgs_a',
        runId: 'run_bg_1',
        messageId: 'msg_bg_1',
        interactionId: 'int_bg_1',
        toolCallId: 'tc_bg_1',
        name: 'bash',
        source: 'native',
        argumentsPreview: 'npm test',
      },
    })

    render(
      <BotGroupInteractionInboxContext.Provider value={sharedInbox}>
        <BotGroupRoomView
          lang="zh"
          sidebarCollapsed={false}
          onExpandSidebar={vi.fn()}
          onNewConversation={vi.fn()}
          onSelectConversation={vi.fn()}
        />
      </BotGroupInteractionInboxContext.Provider>,
    )

    expect(await screen.findByText('等待你的确认：')).toBeInTheDocument()
    expect(screen.getByText('npm test')).toBeInTheDocument()

    // `followDefault` resolves to the global external CLI runtime instead of hardcoded builtin
    expect(
      resolveEffectiveBotRuntime(BOTS[0], {
        kind: 'external',
        externalAgentId: 'codex',
        externalModel: 'gpt-5',
      }),
    ).toEqual({
      kind: 'external',
      externalAgentId: 'codex',
      externalModel: 'gpt-5',
    })
  })

  it('renders persisted settled tool trace and html_render view from seat conversation', async () => {
    vi.mocked(chatApi.getConversation).mockImplementation(async (convId) => {
      if (convId === 'conv_bgs_a') {
        return {
          id: 'conv_bgs_a',
          messages: [
            { id: 'bgt_op_1', role: 'user', content: 'prompt', timestamp: 2000 },
            {
              id: 'asst_1',
              role: 'assistant',
              content: '建议将群消息与成员席位回合拆表存储，请方团帮忙审查索引。',
              reasoning: '先检查表结构再绘制索引示意图。',
              timestamp: 2001,
              tool_calls: [
                {
                  id: 'tc_read_1',
                  name: 'read_file',
                  status: 'completed',
                  arguments: '{"path":"group_rooms.rs"}',
                },
                {
                  id: 'tc_html_1',
                  name: 'html_render',
                  status: 'completed',
                  structured_content: {
                    type: 'html_render',
                    attachmentId: 'htmlrender-test-1.html',
                    title: '群聊架构图',
                    height: 360,
                  },
                },
              ],
            },
          ],
        } as never
      }
      return { id: convId, messages: [] } as never
    })

    render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    expect(await screen.findByText('大家一起评估一下新的群聊存储结构')).toBeInTheDocument()
    // Persisted tool trace toggle appears even though turn is already completed
    const traceBtn = await screen.findByRole('button', { name: /思考过程 · 1 项工具调用/ })
    fireEvent.click(traceBtn)
    expect(await screen.findByText('先检查表结构再绘制索引示意图。')).toBeInTheDocument()
    // Persisted html_render iframe is rendered inline
    expect(await screen.findByTitle('群聊架构图')).toBeInTheDocument()
  })

  it('isolates drafts per group/thread via composerDraft and ignores IME composition Enter on @mention popup', async () => {
    const { rerender } = render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    await screen.findByText('大家一起评估一下新的群聊存储结构')
    const textarea = screen.getByPlaceholderText(/在「架构与审查群」发消息/) as HTMLTextAreaElement

    // Typing `@方` opens mention popup; IME composing Enter MUST NOT insert mention or send!
    fireEvent.change(textarea, { target: { value: '@方', selectionStart: 2 } })
    expect(screen.getByRole('listbox')).toBeInTheDocument()
    const imeEvent = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
    Object.defineProperty(imeEvent, 'isComposing', { value: true })
    textarea.dispatchEvent(imeEvent)
    expect(textarea.value).toBe('@方')
    expect(api.botGroupRoomSend).not.toHaveBeenCalled()

    // Draft in main room is isolated from sub-thread `bgt_sub1`
    fireEvent.change(textarea, { target: { value: '主房间草稿', selectionStart: 5 } })
    window.location.hash = '#chat/groups/bgr_room1/bgt_sub1'
    fireEvent(window, new HashChangeEvent('hashchange'))
    await waitFor(() => {
      expect(textarea.value).toBe('')
    })
    fireEvent.change(textarea, { target: { value: '子话题草稿', selectionStart: 5 } })

    // Switching back to main room restores main room draft
    window.location.hash = '#chat/groups/bgr_room1'
    fireEvent(window, new HashChangeEvent('hashchange'))
    await waitFor(() => {
      expect(textarea.value).toBe('主房间草稿')
    })

    // Removing the active group from snapshot navigates away cleanly instead of keeping a zombie page
    setBotsSnapshotLocal({ bots: BOTS, groupRooms: [] })
    rerender(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )
    await waitFor(() => {
      expect(window.location.hash).toBe('#chat')
    })
  })

  it('uses scanGroupMentions for inline bubble highlights so emails, quotes, and code spans are never highlighted', async () => {
    const sampleText = '联系 foo@momo.com 或 "@方团" 以及 `@墨墨`，真正点名 @方团 请看下'
    vi.mocked(api.botGroupRoomPage).mockResolvedValue({
      room: ROOM,
      hasEarlier: false,
      messages: [
        {
          ...PAGE.messages[0],
          id: 'bgm_inline_highlight',
          text: sampleText,
          turns: [],
        },
      ],
    })

    const { container } = render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    await screen.findByText(/真正点名/)
    const badges = container.querySelectorAll('.kv-group-inline-mention')
    expect(badges).toHaveLength(1)
    expect(badges[0].textContent).toBe('@方团')
  })

  it('portals single-row chrome into titlebarHost with zero pane header and inline thread breadcrumb', async () => {
    const titlebarHost = document.createElement('div')
    document.body.appendChild(titlebarHost)
    window.location.hash = '#chat/groups/bgr_room1/bgt_sub1'

    try {
      const { container } = render(
        <BotGroupRoomView
          lang="zh"
          sidebarCollapsed={false}
          onExpandSidebar={vi.fn()}
          onNewConversation={vi.fn()}
          onSelectConversation={vi.fn()}
          titlebarHost={titlebarHost}
        />,
      )

      await screen.findByText('大家一起评估一下新的群聊存储结构')
      expect(container.querySelector('header')).toBeNull()
      expect(titlebarHost.querySelector('[data-group-titlebar-pill]')?.textContent).toContain('架构与审查群')
      expect(titlebarHost.querySelector('[data-group-thread-breadcrumb]')?.textContent).toContain('性能优化专题')
    } finally {
      titlebarHost.remove()
    }
  })

  it('renders failed turn Retry/Reassign card, waiting_peer status, taskWaits bar, and blocks bare @mention sends', async () => {
    const failedMsg = {
      ...PAGE.messages[0],
      id: 'bgm_fail_case',
      turns: [
        {
          operationId: 'bgt_op_fail',
          messageId: 'bgm_fail_case',
          botId: 'bot_a',
          botName: '墨墨',
          avatar: { kind: 'mascot' as const, id: 'seahorse' },
          color: '#1d6bf0',
          conversationId: 'conv_bgs_a',
          status: 'failed' as const,
          error: 'API 区域受限 (400)',
          errorCode: 'FAILED_PRECONDITION',
          subagentIds: ['conv_sub_123456'],
          quiet: false,
          createdAt: 2000,
          completedAt: 2100,
        },
        {
          operationId: 'bgt_op_wait_peer',
          messageId: 'bgm_fail_case',
          botId: 'bot_b',
          botName: '方团',
          avatar: { kind: 'mascot' as const, id: 'owl' },
          color: '#6d48e5',
          conversationId: 'conv_bgs_b',
          status: 'waiting_peer' as const,
          waitingForOperationIds: ['bgt_op_fail'],
          quiet: false,
          createdAt: 2000,
        },
      ],
    }

    vi.mocked(api.botGroupRoomPage).mockResolvedValue({
      room: ROOM,
      hasEarlier: false,
      messages: [failedMsg],
      taskWaits: [
        {
          operationId: 'bgt_op_wait_peer',
          botId: 'bot_b',
          botName: '方团',
          conversationId: 'conv_bgs_b',
          reason: 'busy_other_thread',
          detail: '正在另一话题执行任务',
        },
      ],
    })
    vi.mocked(api.botGroupRoomRetryTurn).mockResolvedValue(failedMsg)
    vi.mocked(api.botGroupRoomReassignTurn).mockResolvedValue(failedMsg)

    const { container } = render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    expect(await screen.findByText('API 区域受限 (400)')).toBeInTheDocument()
    // Error code is kept in tooltip rather than raw inline chip noise
    expect(screen.queryByText('FAILED_PRECONDITION')).not.toBeInTheDocument()
    expect(screen.getByText('API 区域受限 (400)').closest('[title]')).toHaveAttribute(
      'title',
      '错误码: FAILED_PRECONDITION',
    )
    expect(screen.getByText('正在另一话题执行任务')).toBeInTheDocument()
    expect(screen.getByText(/等待队友子任务回传/)).toBeInTheDocument()

    // Retry button calls botGroupRoomRetryTurn
    fireEvent.click(screen.getByRole('button', { name: '重试' }))
    await waitFor(() => {
      expect(api.botGroupRoomRetryTurn).toHaveBeenCalledWith('bgr_room1', 'bgt_op_fail')
    })

    // Reassign dropdown opens with candidate soulSummary, closes on Escape, and calls botGroupRoomReassignTurn
    fireEvent.click(screen.getByRole('button', { name: '改派其他成员' }))
    const reassignMenu = screen.getByRole('menu')
    expect(within(reassignMenu).getByText('代码审查')).toBeInTheDocument()
    fireEvent.keyDown(window, { key: 'Escape' })
    expect(screen.queryByRole('menu')).not.toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: '改派其他成员' }))
    fireEvent.click(screen.getByRole('menuitem', { name: /方团/ }))
    await waitFor(() => {
      expect(api.botGroupRoomReassignTurn).toHaveBeenCalledWith('bgr_room1', 'bgt_op_fail', 'bot_b')
    })

    // Bare @mention is blocked from sending (even on Enter)
    const textarea = screen.getByPlaceholderText(/在「架构与审查群」发消息/)
    fireEvent.change(textarea, { target: { value: '@方团' } })
    expect(screen.getByText(/避免发送纯 @点名/)).toBeInTheDocument()
    expect(container.querySelector('button[aria-label="发送"]')).toBeDisabled()
    fireEvent.keyDown(textarea, { key: 'Enter' })
    expect(api.botGroupRoomSend).not.toHaveBeenCalled()
  })

  it('opens the right group side panel, portals tabs into dockToolbarHost, and loads/saves GROUP_MEMORY.md', async () => {
    const dockToolbarHost = document.createElement('div')
    document.body.appendChild(dockToolbarHost)
    try {
      render(
        <BotGroupRoomView
          lang="zh"
          sidebarCollapsed={false}
          onExpandSidebar={vi.fn()}
          onNewConversation={vi.fn()}
          onSelectConversation={vi.fn()}
          dockToolbarHost={dockToolbarHost}
          inspectorOpen
        />,
      )

      await screen.findByText('大家一起评估一下新的群聊存储结构')
      // Switch to Memory & Schedules tab (rendered inside dockToolbarHost portal on Windows/Linux)
      fireEvent.click(screen.getByRole('button', { name: '记忆' }))
      const memTextarea = await screen.findByLabelText('GROUP_MEMORY.md')
      await waitFor(() => {
        expect((memTextarea as HTMLTextAreaElement).value).toContain('Use SQLite WAL')
      })

      fireEvent.change(memTextarea, { target: { value: '# Group Memory\n- Updated rule' } })
      expect(screen.getByText('有未保存修改')).toBeInTheDocument()
      fireEvent.keyDown(memTextarea, { key: 's', ctrlKey: true })
      await waitFor(() => {
        expect(api.botGroupRoomMemoryWrite).toHaveBeenCalledWith(
          'bgr_room1',
          '# Group Memory\n- Updated rule',
          'sig_1',
        )
      })
      expect(await screen.findByText('已保存')).toBeInTheDocument()
    } finally {
      dockToolbarHost.remove()
    }
  })

  it('replaces composer with archived banner + Restore CTA when room is archived', async () => {
    const archivedRoom: BotGroupRoom = { ...ROOM, archived: true }
    setBotsSnapshotLocal({ bots: BOTS, groupRooms: [archivedRoom] })
    vi.mocked(api.botGroupRoomPage).mockResolvedValue({
      room: archivedRoom,
      hasEarlier: false,
      messages: PAGE.messages,
    })
    vi.mocked(api.botGroupRoomMarkRead).mockResolvedValue(archivedRoom)
    vi.mocked(api.botGroupRoomArchive).mockResolvedValue({ ...ROOM, archived: false })

    const { container } = render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    expect(await screen.findByText('该群聊已归档')).toBeInTheDocument()
    expect(container.querySelector('.kv-group-composer-textarea')).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: '恢复群聊' }))
    await waitFor(() => {
      expect(api.botGroupRoomArchive).toHaveBeenCalledWith('bgr_room1', false)
    })
  })

  it('renders dedicated fork anchor label and active sub-thread title in composer placeholder', async () => {
    window.location.hash = '#chat/groups/bgr_room1/bgt_sub1'
    vi.mocked(api.botGroupRoomPage).mockResolvedValue({
      room: ROOM,
      hasEarlier: false,
      messages: [
        {
          sequence: 1,
          id: 'bgm_fork_anchor',
          groupId: 'bgr_room1',
          threadId: 'bgt_sub1',
          author: { kind: 'owner' },
          kind: {
            type: 'cross_chat_brief',
            source_conversation_id: 'bgm_1',
            source_title: '分叉源消息',
            note: true,
          },
          text: '分叉上下文锚点：\n原消息：需要深入分析鉴权竞态条件',
          rootRequestId: 'bgm_fork_anchor',
          rootSequence: 1,
          hop: 0,
          createdAt: 2500,
          turns: [],
        },
      ],
    })

    render(
      <BotGroupRoomView
        lang="zh"
        sidebarCollapsed={false}
        onExpandSidebar={vi.fn()}
        onNewConversation={vi.fn()}
        onSelectConversation={vi.fn()}
      />,
    )

    expect(await screen.findByText('从主群消息分叉')).toBeInTheDocument()
    expect(screen.queryByText('简报备注')).not.toBeInTheDocument()
    expect(screen.getByText('需要深入分析鉴权竞态条件')).toBeInTheDocument()
    expect(screen.getByPlaceholderText(/在「性能优化专题」发消息/)).toBeInTheDocument()
  })
})
