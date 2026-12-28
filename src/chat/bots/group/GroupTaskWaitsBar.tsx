import { Clock, Globe, Hourglass, PauseCircle, ShieldAlert, Users } from 'lucide-react'
import type { BotGroupTaskWait, BotGroupTaskWaitReason } from '../../../api/botContracts'

function waitReasonText(reason: BotGroupTaskWaitReason, detail: string | null | undefined, zh: boolean): string {
  if (detail && detail.trim()) return detail.trim()
  switch (reason) {
    case 'busy_other_thread':
      return zh ? '正在另一话题执行任务' : 'Busy in another thread'
    case 'waiting_peer':
      return zh ? '等待同群队友子任务回传' : 'Waiting for peer subtask'
    case 'waiting_paused':
      return zh ? '成员已暂停，恢复后自动投递' : 'Paused; will deliver on resume'
    case 'waiting_approval':
      return zh ? '等待工具权限确认或回答' : 'Awaiting tool approval or input'
    case 'remote_sending':
      return zh ? '正在投递至远端设备' : 'Delivering to remote device'
    case 'queued':
    default:
      return zh ? '排队等待席位空闲' : 'Queued for seat'
  }
}

function WaitReasonIcon({ reason }: { reason: BotGroupTaskWaitReason }) {
  switch (reason) {
    case 'waiting_peer':
      return <Users size={12} className="shrink-0 text-[var(--accent)]" />
    case 'waiting_paused':
      return <PauseCircle size={12} className="shrink-0 text-warning" />
    case 'waiting_approval':
      return <ShieldAlert size={12} className="shrink-0 text-warning" />
    case 'remote_sending':
      return <Globe size={12} className="shrink-0 text-[var(--accent)]" />
    case 'busy_other_thread':
      return <Clock size={12} className="shrink-0 text-[var(--text-muted)]" />
    case 'queued':
    default:
      return <Hourglass size={12} className="shrink-0 text-[var(--text-muted)]" />
  }
}

export function GroupTaskWaitsBar({
  waits,
  zh,
  onSelectConversation,
}: {
  waits: readonly BotGroupTaskWait[]
  zh: boolean
  onSelectConversation?: (conversationId: string) => void
}) {
  if (waits.length === 0) return null

  return (
    <div
      role="status"
      aria-live="polite"
      className="kv-group-waits-bar shrink-0 px-6 pb-1.5"
    >
      <div className="mx-auto flex w-full max-w-3xl flex-wrap items-center gap-1.5 rounded-xl border border-[var(--divider)] bg-[color-mix(in_srgb,var(--text)_2.5%,var(--theme-surface))] px-3 py-1.5 text-[12px] text-[var(--text-muted)]">
        <span className="shrink-0 font-medium text-[var(--text)]">
          {zh ? '等待中：' : 'Waiting:'}
        </span>
        {waits.map((w) => {
          const text = waitReasonText(w.reason, w.detail, zh)
          const interactive = w.reason === 'waiting_approval' && Boolean(onSelectConversation)
          return interactive ? (
            <button
              key={w.operationId}
              type="button"
              onClick={() => onSelectConversation?.(w.conversationId)}
              className="inline-flex min-w-0 max-w-full items-center gap-1.5 rounded-full border border-warning/35 bg-warning/10 px-2 py-0.5 text-[11.5px] text-[var(--text)] transition-colors hover:bg-warning/15"
            >
              <WaitReasonIcon reason={w.reason} />
              <span className="shrink-0 font-medium">{w.botName}</span>
              <span className="truncate text-[var(--text-muted)]">{text}</span>
            </button>
          ) : (
            <span
              key={w.operationId}
              title={`${w.botName}: ${text}`}
              className="inline-flex min-w-0 max-w-full items-center gap-1.5 rounded-full bg-[color-mix(in_srgb,var(--text)_5%,transparent)] px-2 py-0.5 text-[11.5px]"
            >
              <WaitReasonIcon reason={w.reason} />
              <span className="shrink-0 font-medium text-[var(--text)]">{w.botName}</span>
              <span className="truncate">{text}</span>
            </span>
          )
        })}
      </div>
    </div>
  )
}
