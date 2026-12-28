import { useEffect, useMemo, useState } from 'react'
import { Check, Users } from 'lucide-react'
import { api } from '../../../api/tauri'
import { IconButton } from '../../../components/Button'
import { notifyError } from '../../../components/appNoticeStore'
import { useLang } from '../../../components/i18n'
import { botErrorMessage, useBotsSnapshot } from '../botsStore'
import { BotGroupAvatar } from './BotGroupAvatar'

export function SendToGroupButton({
  conversationId,
  content,
  disabled = false,
}: {
  conversationId?: string | null
  content: string
  disabled?: boolean
}) {
  const lang = useLang()
  const zh = lang === 'zh'
  const { bots, groupRooms = [] } = useBotsSnapshot()
  const [open, setOpen] = useState(false)
  const [sendingId, setSendingId] = useState<string | null>(null)
  const [sent, setSent] = useState(false)

  useEffect(() => {
    if (!open) return
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopPropagation()
        setOpen(false)
      }
    }
    window.addEventListener('keydown', onKeyDown, true)
    return () => window.removeEventListener('keydown', onKeyDown, true)
  }, [open])

  const activeGroups = useMemo(
    () => groupRooms.filter((g) => !g.archived),
    [groupRooms],
  )
  const botById = useMemo(() => new Map(bots.map((b) => [b.id, b])), [bots])

  if (!conversationId || activeGroups.length === 0 || !content.trim()) {
    return null
  }

  const handleSend = async (groupId: string, note: boolean) => {
    if (sendingId) return
    setSendingId(groupId)
    try {
      await api.botGroupRoomSendFromChat({
        groupId,
        sourceConversationId: conversationId,
        brief: content.trim(),
        note,
      })
      setOpen(false)
      setSent(true)
      window.setTimeout(() => setSent(false), 2000)
    } catch (err) {
      notifyError(botErrorMessage(err))
    } finally {
      setSendingId(null)
    }
  }

  return (
    <div className="relative inline-flex">
      <IconButton
        size="xs"
        disabled={disabled || Boolean(sendingId)}
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        label={sent ? (zh ? '已发送到群聊' : 'Sent to group') : (zh ? '发送到群聊' : 'Send to group')}
      >
        {sent ? (
          <Check size={13} strokeWidth={2} className="chat-motion-pop" />
        ) : (
          <Users size={13} strokeWidth={2} />
        )}
      </IconButton>

      {open && (
        <>
          <div className="fixed inset-0 z-30" onClick={() => setOpen(false)} aria-hidden="true" />
          <div
            role="menu"
            className="kv-menu chat-motion-popover absolute bottom-full left-0 z-40 mb-1.5 w-60"
          >
            <div className="px-2.5 py-1 text-[11px] font-medium text-[var(--text-muted)]">
              {zh ? '发送到数字员工群聊' : 'Send to Bot Group'}
            </div>
            {activeGroups.map((group) => {
              const members = group.members
                .map((m) => botById.get(m.botId))
                .filter((b): b is NonNullable<typeof b> => Boolean(b))
              return (
                <div key={group.id} className="flex items-center gap-1 pr-1">
                  <button
                    type="button"
                    role="menuitem"
                    disabled={sendingId === group.id}
                    onClick={() => void handleSend(group.id, false)}
                    className="kv-menu-item flex min-w-0 flex-1 items-center gap-2"
                  >
                    <BotGroupAvatar members={members} size={18} />
                    <span className="min-w-0 flex-1 truncate">{group.name}</span>
                  </button>
                  <button
                    type="button"
                    disabled={sendingId === group.id}
                    title={zh ? '仅作群内简报备注（不唤醒成员回复）' : 'Post as note without waking bots'}
                    onClick={() => void handleSend(group.id, true)}
                    className="shrink-0 rounded px-1.5 py-0.5 text-[10.5px] text-[var(--text-muted)] hover:bg-[var(--theme-surface-hover)] hover:text-[var(--text)]"
                  >
                    {zh ? '备注' : 'Note'}
                  </button>
                </div>
              )
            })}
          </div>
        </>
      )}
    </div>
  )
}
