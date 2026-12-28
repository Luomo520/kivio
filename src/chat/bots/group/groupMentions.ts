import type { BotGroupReplyMode, BotSummary } from '../../../api/botContracts'

export interface GroupMemberOption {
  botId: string
  name: string
  slug?: string | null
}

const EVERYONE_ALIASES = ['everyone', '所有人', '全体成员', '全体', 'all'] as const

function isAtSign(ch: string | undefined): boolean {
  return ch === '@' || ch === '＠'
}

function isWordAscii(ch: string | undefined): boolean {
  if (!ch) return false
  const code = ch.charCodeAt(0)
  return (
    (code >= 48 && code <= 57)
    || (code >= 65 && code <= 90)
    || (code >= 97 && code <= 122)
    || ch === '_'
    || ch === '-'
  )
}

function isMentionPrefixBoundary(prev: string | undefined): boolean {
  if (!prev) return true
  if (
    isWordAscii(prev)
    || prev === '/'
    || prev === '@'
    || prev === '＠'
    || prev === '.'
    || prev === '='
    || prev === '#'
  ) {
    return false
  }
  return true
}

function isStrongEnd(after: string): boolean {
  if (!after) return true
  const first = after[0]
  if (first === '.') {
    const next = after[1]
    return !next || /\s/.test(next)
  }
  return /\s/.test(first) || ',:;!?)]'.includes(first)
}

function isCjkOrFullwidthGluedEnd(after: string): boolean {
  if (!after) return false
  const code = after.charCodeAt(0)
  return (
    code === 0xff0c // ，
    || code === 0x3001 // 、
    || code === 0x3002 // 。
    || code === 0xff1a // ：
    || code === 0xff1b // ；
    || code === 0xff01 // ！
    || code === 0xff1f // ？
    || code === 0xff09 // ）
    || code === 0x3011 // 】
    || (code >= 0x3040 && code <= 0x30ff)
    || (code >= 0x3400 && code <= 0x4dbf)
    || (code >= 0x4e00 && code <= 0x9fff)
    || (code >= 0xac00 && code <= 0xd7af)
  )
}

function isLeadingSeparator(ch: string): boolean {
  return /\s/.test(ch) || ',:!?，、：！？'.includes(ch)
}

/**
 * 与后端 `crates/kivio-work/src/bots/group_mentions.rs::blank_unaddressed_spans` 对齐：
 * 抹除 `<quoted_room_history>`、围栏代码块、行内代码、`>` 引用行、双引号引述与 `@/path` 文件引用，
 * 避免代码或引述文本误触发群内 `@点名`。
 */
export function blankUnaddressedSpans(text: string): string {
  if (!text) return ''
  let out = text.replace(/<quoted_room_history[\s\S]*?(?:<\/quoted_room_history>|$)/gi, (m) =>
    m.replace(/[^\r\n]/g, ' '),
  )

  const lines = out.split('\n')
  let inFence = false
  let fenceChar = ''
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]
    const trimmed = line.trimStart()
    const fenceMatch = /^(`{3,}|~{3,})/.exec(trimmed)
    if (fenceMatch) {
      const marker = fenceMatch[1][0]
      if (!inFence) {
        inFence = true
        fenceChar = marker
      } else if (marker === fenceChar) {
        inFence = false
        fenceChar = ''
      }
      lines[i] = line.replace(/[^\r]/g, ' ')
      continue
    }
    if (inFence || trimmed.startsWith('>')) {
      lines[i] = line.replace(/[^\r]/g, ' ')
    }
  }
  out = lines.join('\n')

  // 行内代码
  out = out.replace(/`[^`\n]+`/g, (m) => ' '.repeat(m.length))
  // 英文与中文双引号引述
  out = out.replace(/"[^"\n]+"/g, (m) => ' '.repeat(m.length))
  out = out.replace(/“[^”]+”/g, (m) => m.replace(/[^\r\n]/g, ' '))
  // `@/path`、`@~/path`、`@./path`、`@../path`、`@\path` 或 `@C:\path` 文件引用
  out = out.replace(/@(?:~\/|\.{0,2}\/|\\|[A-Za-z]:[/\\])\S+/g, (m) => ' '.repeat(m.length))

  return out
}

export interface ParsedMentionSpan {
  start: number
  end: number
  leading: boolean
  kind: 'member' | 'everyone' | 'ambiguous' | 'unknown'
  botId?: string
}

export function scanGroupMentions(
  text: string,
  members: readonly GroupMemberOption[],
): ParsedMentionSpan[] {
  const cleaned = blankUnaddressedSpans(text)
  if (!cleaned.includes('@') && !cleaned.includes('＠')) {
    return []
  }

  const memberAliases: Array<{ botId: string; lower: string }> = []
  for (const member of members) {
    const name = member.name.trim()
    if (name) {
      memberAliases.push({ botId: member.botId, lower: name.toLowerCase() })
    }
    const slug = member.slug?.trim()
    if (slug && slug.toLowerCase() !== name.toLowerCase()) {
      memberAliases.push({ botId: member.botId, lower: slug.toLowerCase() })
    }
  }

  const lower = cleaned.toLowerCase()
  const mentions: ParsedMentionSpan[] = []
  let leadingEnd: number | null = 0

  let i = 0
  while (i < cleaned.length) {
    const ch = cleaned[i]
    if (!isAtSign(ch)) {
      i += 1
      continue
    }
    const prevEnd = mentions.length > 0 ? mentions[mentions.length - 1].end : undefined
    if (prevEnd !== undefined && i < prevEnd) {
      i += 1
      continue
    }
    const prev = i > 0 && prevEnd !== i ? cleaned[i - 1] : undefined
    if (!isMentionPrefixBoundary(prev)) {
      i += 1
      continue
    }

    let leading = false
    if (leadingEnd !== null) {
      leading = true
      for (let k = leadingEnd; k < i; k++) {
        if (!isLeadingSeparator(cleaned[k])) {
          leading = false
          break
        }
      }
    }

    const afterAt = i + 1
    let longestSpelled = 0
    let strongLen: number | null = null
    const strongIds: string[] = []
    let gluedLen: number | null = null
    const gluedIds: string[] = []

    for (const alias of memberAliases) {
      if (!lower.startsWith(alias.lower, afterAt)) continue
      const consumed = alias.lower.length
      if (consumed > longestSpelled) longestSpelled = consumed
      const after = cleaned.slice(afterAt + consumed)
      if (isStrongEnd(after)) {
        if (strongLen === null || consumed > strongLen) {
          strongLen = consumed
          strongIds.length = 0
          strongIds.push(alias.botId)
        } else if (consumed === strongLen && !strongIds.includes(alias.botId)) {
          strongIds.push(alias.botId)
        }
      } else if (consumed >= longestSpelled && isCjkOrFullwidthGluedEnd(after)) {
        if (gluedLen === null || consumed > gluedLen) {
          gluedLen = consumed
          gluedIds.length = 0
          gluedIds.push(alias.botId)
        } else if (consumed === gluedLen && !gluedIds.includes(alias.botId)) {
          gluedIds.push(alias.botId)
        }
      }
    }

    const useGlued = gluedLen !== null && gluedLen === longestSpelled && longestSpelled > 0
    const bestLen = useGlued ? gluedLen : strongLen
    const bestIds = useGlued ? gluedIds : strongIds

    let broadcastLen: number | null = null
    for (const token of EVERYONE_ALIASES) {
      const tokenLower = token.toLowerCase()
      if (!lower.startsWith(tokenLower, afterAt)) continue
      const consumed = tokenLower.length
      const after = cleaned.slice(afterAt + consumed)
      if (isStrongEnd(after) || (consumed >= longestSpelled && isCjkOrFullwidthGluedEnd(after))) {
        broadcastLen = broadcastLen === null ? consumed : Math.max(broadcastLen, consumed)
      }
    }

    let span: ParsedMentionSpan
    if (broadcastLen !== null && bestLen === null) {
      span = { start: i, end: afterAt + broadcastLen, leading, kind: 'everyone' }
    } else if (bestLen !== null) {
      const clashWithBroadcast = broadcastLen === bestLen
      span = bestIds.length > 1 || clashWithBroadcast
        ? { start: i, end: afterAt + bestLen, leading, kind: 'ambiguous' }
        : { start: i, end: afterAt + bestLen, leading, kind: 'member', botId: bestIds[0] }
    } else {
      let end = afterAt
      while (end < cleaned.length && !/\s/.test(cleaned[end]) && !isAtSign(cleaned[end])) {
        end += 1
      }
      span = { start: i, end, leading, kind: 'unknown' }
    }

    leadingEnd = span.leading ? span.end : null
    mentions.push(span)
    i = Math.max(afterAt, span.end)
  }

  return mentions
}

export function parseGroupMentions(
  text: string,
  members: readonly GroupMemberOption[],
): { everyone: boolean; botIds: string[] } {
  const spans = scanGroupMentions(text, members)
  let everyone = false
  const botIds: string[] = []
  const seen = new Set<string>()
  for (const span of spans) {
    if (span.kind === 'everyone') {
      everyone = true
    } else if (span.kind === 'member' && span.botId && !seen.has(span.botId)) {
      seen.add(span.botId)
      botIds.push(span.botId)
    }
  }
  return { everyone, botIds }
}

function detectCompactCommand(
  rawText: string,
  mentions: readonly ParsedMentionSpan[],
): { at: number; instructions: string | null } | null {
  const skipSeparators = (from: number): number => {
    let idx = from
    while (idx < rawText.length && isLeadingSeparator(rawText[idx])) {
      idx += 1
    }
    return idx
  }

  let cursor = skipSeparators(0)
  for (const m of mentions) {
    if (m.start === cursor && m.kind !== 'unknown') {
      cursor = skipSeparators(m.end)
    }
  }

  const tail = rawText.slice(cursor)
  if (!tail.toLowerCase().startsWith('/compact')) {
    return null
  }
  const rest = tail.slice('/compact'.length)
  if (rest && !/^\s/.test(rest)) {
    return null
  }
  const instructions = rest.trim()
  return {
    at: cursor,
    instructions: instructions.length > 0 ? instructions : null,
  }
}

export function parseGroupCompactCommand(
  text: string,
  members: readonly GroupMemberOption[] = [],
): { isCompact: boolean; instructions: string | null } {
  const mentions = members.length > 0 ? scanGroupMentions(text, members) : []
  const detected = detectCompactCommand(text, mentions)
  if (!detected) {
    return { isCompact: false, instructions: null }
  }
  return {
    isCompact: true,
    instructions: detected.instructions,
  }
}

export interface GroupDraftAudience {
  isCompact: boolean
  compactInstructions: string | null
  explicitMention: boolean
  everyone: boolean
  botIds: string[]
}

export function computeGroupDraftAudience(
  text: string,
  members: readonly GroupMemberOption[],
  replyMode: BotGroupReplyMode,
): GroupDraftAudience {
  const allSpans = scanGroupMentions(text, members)
  const compact = detectCompactCommand(text, allSpans)
  const cutoff = compact ? compact.at : Number.POSITIVE_INFINITY
  const effectiveSpans = allSpans.filter((m) => m.start < cutoff)
  const allIds = members.map((m) => m.botId)

  let everyone = false
  const explicitIds: string[] = []
  const seen = new Set<string>()
  for (const span of effectiveSpans) {
    if (span.kind === 'everyone') {
      everyone = true
      for (const id of allIds) {
        if (!seen.has(id)) {
          seen.add(id)
          explicitIds.push(id)
        }
      }
    } else if (span.kind === 'member' && span.botId && !seen.has(span.botId)) {
      seen.add(span.botId)
      explicitIds.push(span.botId)
    }
  }

  if (explicitIds.length > 0) {
    return {
      isCompact: compact !== null,
      compactInstructions: compact?.instructions ?? null,
      explicitMention: true,
      everyone,
      botIds: explicitIds,
    }
  }

  // `/compact` 未显式点名时，如果群默认不是单个 bot，则压缩所有席位
  if (compact !== null) {
    if (replyMode.kind === 'bot' && allIds.includes(replyMode.botId)) {
      return {
        isCompact: true,
        compactInstructions: compact.instructions,
        explicitMention: false,
        everyone: false,
        botIds: [replyMode.botId],
      }
    }
    return {
      isCompact: true,
      compactInstructions: compact.instructions,
      explicitMention: false,
      everyone: true,
      botIds: allIds,
    }
  }

  if (replyMode.kind === 'all') {
    return {
      isCompact: false,
      compactInstructions: null,
      explicitMention: false,
      everyone: true,
      botIds: allIds,
    }
  }
  if (replyMode.kind === 'bot') {
    const target = allIds.includes(replyMode.botId) ? [replyMode.botId] : []
    return {
      isCompact: false,
      compactInstructions: null,
      explicitMention: false,
      everyone: false,
      botIds: target,
    }
  }
  return {
    isCompact: false,
    compactInstructions: null,
    explicitMention: false,
    everyone: false,
    botIds: [],
  }
}

export function formatGroupAudienceLabel(
  audience: GroupDraftAudience,
  members: readonly GroupMemberOption[],
  zh: boolean,
): string {
  const nameById = new Map(members.map((m) => [m.botId, m.name]))
  const names = audience.botIds.map((id) => nameById.get(id)).filter(Boolean) as string[]
  if (audience.isCompact) {
    if (names.length === members.length && members.length > 0) {
      return zh ? '将压缩全部成员席位上下文' : 'Will compact all member contexts'
    }
    return zh
      ? `将压缩上下文：${names.map((n) => `@${n}`).join('、')}`
      : `Will compact: ${names.map((n) => `@${n}`).join(', ')}`
  }
  if (names.length === 0) {
    return zh ? '仅记录发言（使用 @成员 唤醒回复）' : 'Post without waking bots (use @name to wake)'
  }
  if (names.length === members.length && members.length > 1) {
    return zh
      ? `全部 ${names.length} 位成员将并行回复`
      : `All ${names.length} members will reply`
  }
  return zh
    ? `将唤醒：${names.map((n) => `@${n}`).join('、')}`
    : `Will wake: ${names.map((n) => `@${n}`).join(', ')}`
}

export function detectActiveMentionQuery(
  text: string,
  caretIndex: number,
): { start: number; end: number; query: string } | null {
  const safeCaret = Math.max(0, Math.min(caretIndex, text.length))
  const before = text.slice(0, safeCaret)
  let atPos = -1
  for (let i = before.length - 1; i >= 0; i--) {
    const ch = before[i]
    if (ch === '@' || ch === '＠') {
      const prev = i > 0 ? before[i - 1] : undefined
      if (isMentionPrefixBoundary(prev)) {
        atPos = i
      }
      break
    }
    if (ch === '\n' || ch === '\r' || ch === ' ' || ch === '\t') {
      break
    }
  }
  if (atPos < 0) return null
  const query = before.slice(atPos + 1)
  if (query.startsWith('/') || query.startsWith('./') || query.startsWith('../')) return null
  return { start: atPos, end: safeCaret, query }
}

export function applyMentionInsertion(
  text: string,
  range: { start: number; end: number },
  mentionName: string,
): { text: string; caret: number } {
  const before = text.slice(0, range.start)
  const after = text.slice(range.end)
  const needsSpace = !after.startsWith(' ')
  const inserted = `@${mentionName}${needsSpace ? ' ' : ''}`
  return {
    text: `${before}${inserted}${after}`,
    caret: before.length + inserted.length,
  }
}

export function prefixDraftWithMention(draft: string, botName: string): string {
  const token = `@${botName}`
  if (draft.includes(token)) return draft
  const trimmed = draft.trimStart()
  return trimmed ? `${token} ${trimmed}` : `${token} `
}

export function parseGroupThreadCommand(
  text: string,
): { isThread: boolean; title: string | null } {
  const trimmed = text.trim()
  if (!/^\/thread(?:\s|$)/i.test(trimmed)) {
    return { isThread: false, title: null }
  }
  const rest = trimmed.slice('/thread'.length).trim()
  return {
    isThread: true,
    title: rest.length > 0 ? rest : null,
  }
}

/**
 * Returns true when the draft only contains `@member` / `@everyone` mentions and punctuation/whitespace
 * without any actual message body (and is not `/compact` or `/thread`), so the UI can prevent
 * accidental bare `@Name` sends.
 */
export function isBareMentionOnlyDraft(
  text: string,
  members: readonly GroupMemberOption[],
): boolean {
  const trimmed = text.trim()
  if (!trimmed) return false
  if (parseGroupCompactCommand(trimmed, members).isCompact) return false
  if (parseGroupThreadCommand(trimmed).isThread) return false
  const spans = scanGroupMentions(trimmed, members).filter(
    (s) => s.kind === 'member' || s.kind === 'everyone',
  )
  if (spans.length === 0) return false
  let rest = ''
  let cursor = 0
  for (const s of spans) {
    if (s.start > cursor) rest += trimmed.slice(cursor, s.start)
    cursor = Math.max(cursor, s.end)
  }
  if (cursor < trimmed.length) rest += trimmed.slice(cursor)
  return rest.replace(/[\s,;:!?，、：；！？]+/g, '').length === 0
}

function truncateSegment(str: string, maxChars: number): string {
  const chars = [...str]
  if (chars.length <= maxChars) return str
  return `${chars.slice(0, Math.max(1, maxChars - 1)).join('')}…`
}

export function suggestGroupName(
  pickedBots: readonly Pick<BotSummary, 'name'>[],
  zh: boolean,
): string {
  const names = pickedBots.map((b) => b.name.trim()).filter(Boolean)
  if (names.length === 0) return ''
  if (names.length === 1) return truncateSegment(names[0], 18)
  if (names.length === 2) {
    const joined = names.join(zh ? ' · ' : ' & ')
    if ([...joined].length <= (zh ? 16 : 24)) return joined
    const eachMax = zh ? 7 : 10
    return `${truncateSegment(names[0], eachMax)}${zh ? ' · ' : ' & '}${truncateSegment(names[1], eachMax)}`
  }
  const first = truncateSegment(names[0], zh ? 8 : 14)
  return zh ? `${first} 等${names.length}人群` : `${first} + ${names.length - 1} bots`
}
