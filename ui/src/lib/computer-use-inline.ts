/**
 * The inline Computer Use card's pure layer.
 *
 * The transcript arrives as a flat list of `TurnRecord`s; this module groups
 * them into turns, recognises the Computer Use tools among them, renders a
 * tool call as the one line the card shows, and decides which preview frame
 * belongs to which turn.
 *
 * Everything here is pure: the React layer owns timing, polling and caching.
 */
import type { TurnRecord } from '@/api'

/** How the mark on the app icon reads. */
export type CuCardStatus = 'running' | 'ok' | 'failed'

/** One preview frame, already decoded to a data URL. */
export interface CuCard {
  /** DSH turn the frame belongs to. */
  turn: number
  windowId: string
  appBundleId: string | null
  appName: string | null
  /** `data:image/jpeg;base64,…` */
  src: string
  /** Frame size in pixels, so the card keeps the window's aspect. */
  frameWidth: number
  frameHeight: number
  capturedAtMs: number
  status: CuCardStatus
}

/** One Computer Use tool call, as the muted line under the card. */
export interface CuToolLine {
  turn: number
  /** Tool name without the MCP prefix. */
  name: string
  /** One line, already truncated by the caller if needed. */
  summary: string
  atMs: number
}

/** One turn of the transcript, as the message list draws it. */
export interface TurnBlock {
  turn: number
  records: TurnRecord[]
  user: TurnRecord | null
  assistantText: string[]
  tools: CuToolLine[]
  card: CuCard | null
  /** The badge state for the turn, whether or not a frame exists. */
  status: CuCardStatus
  startedAtMs: number | null
  endedAtMs: number | null
  durationMs: number | null
  running: boolean
}

/** 内联卡的框：Codex 参考帧量出来的宽度，高度给到时间线愿意腾出的最大值。 */
export const CU_CARD_W = 177
export const CU_CARD_MIN_W = 64
export const CU_CARD_MAX_H = 160
export const CU_CARD_EMPTY_H = 114

export interface CuCardSize {
  w: number
  h: number
}

/**
 * 内联卡的尺寸：保持被控窗口的宽高比，整体塞进 177×160 的框。
 *
 * 计算器那种竖长窗口出来是窄条（90×160），Safari 那种宽窗口接近满宽（177×104）。
 * 任何非有限值都退回空态尺寸——卡片算成 NaN/0 会在界面上直接消失。
 */
export function cuCardSize(
  card: { frameWidth: number; frameHeight: number } | null,
): CuCardSize {
  if (card === null) return { w: CU_CARD_W, h: CU_CARD_EMPTY_H }
  const { frameWidth, frameHeight } = card
  if (!(frameWidth > 0) || !(frameHeight > 0)) return { w: CU_CARD_W, h: CU_CARD_EMPTY_H }
  if (!Number.isFinite(frameWidth) || !Number.isFinite(frameHeight)) {
    return { w: CU_CARD_W, h: CU_CARD_EMPTY_H }
  }
  const aspect = frameWidth / frameHeight
  const boxAspect = CU_CARD_W / CU_CARD_MAX_H
  const w = aspect >= boxAspect ? CU_CARD_W : CU_CARD_MAX_H * aspect
  const h = aspect >= boxAspect ? CU_CARD_W / aspect : CU_CARD_MAX_H
  if (!Number.isFinite(w) || !Number.isFinite(h)) return { w: CU_CARD_W, h: CU_CARD_EMPTY_H }
  return { w: Math.max(CU_CARD_MIN_W, Math.round(w)), h: Math.max(40, Math.round(h)) }
}

/** Prefixes the DSH record uses for the managed Computer Use MCP server. */
export const CU_TOOL_PREFIXES = [
  'mcp__agi_mizar_computer_use__',
  'agi_mizar_computer_use__',
  'computer_use__',
  'computer-use__',
] as const

/**
 * The code-mode surface: one `js` tool carries every action instead of eleven
 * structured calls. `js_reset` and `turn_ended` belong to the same server, so
 * a turn that only resets or reports its end still draws the card.
 */
export const CODE_MODE_TOOLS = ['js', 'js_reset', 'turn_ended'] as const
export const CODE_MODE_PREFIXES = ['mcp__node_repl__', 'node_repl__'] as const

/** `true` when this tool name belongs to a Computer Use surface. */
export function isComputerUseTool(name: string): boolean {
  if (CU_TOOL_PREFIXES.some((prefix) => name.startsWith(prefix))) return true
  // DSH records the server-qualified name; a bare `js` is what a future
  // surface that drops the prefix would hand us.
  return (CODE_MODE_TOOLS as readonly string[]).includes(computerUseToolName(name))
}

/** The tool's own name, without the MCP server prefix. */
export function computerUseToolName(name: string): string {
  for (const prefix of [...CU_TOOL_PREFIXES, ...CODE_MODE_PREFIXES]) {
    if (name.startsWith(prefix)) return name.slice(prefix.length)
  }
  return name
}

/**
 * One line for a Computer Use call.
 *
 * The card shows a sentence, not a JSON blob: the arguments are parsed when
 * they are JSON and reduced to the few values a person reads (which app, where
 * the click went, what was typed). Anything unparseable falls back to the tool
 * name, never to a wall of text.
 */
export function toolSummary(name: string, args: string | null): string {
  const tool = computerUseToolName(name)
  const parsed = parseArguments(args)
  switch (tool) {
    case 'list_apps':
      return '列出应用'
    case 'get_app_state': {
      const app = stringField(parsed, 'appBundleId') ?? stringField(parsed, 'app')
      return app === null ? '查看窗口' : `查看 ${app} 窗口`
    }
    case 'click': {
      const x = numberField(parsed, 'x')
      const y = numberField(parsed, 'y')
      return x === null || y === null ? '点击' : `点击 (${x}, ${y})`
    }
    case 'type_text': {
      const text = stringField(parsed, 'text')
      return text === null ? '输入文本' : `输入 “${truncate(text, 24)}”`
    }
    case 'press_key': {
      const key = stringField(parsed, 'key')
      return key === null ? '按键' : `按键 ${key}`
    }
    case 'scroll':
      return '滚动'
    case 'drag':
      return '拖动'
    case 'paste':
      return '粘贴'
    case 'set_value':
      return '设置值'
    case 'select_text':
      return '选择文本'
    case 'perform_secondary_action':
      return '次级操作'
    case 'js': {
      const code = stringField(parsed, 'code')
      if (code === null) return '运行代码'
      const line = firstLine(code)
      return line === null ? '运行代码' : `运行代码 · ${truncate(line, 40)}`
    }
    case 'js_reset':
      return '重置代码环境'
    case 'turn_ended':
      return '结束本轮'
    default:
      return tool
  }
}

/** "41秒", "2分03秒". */
export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.round(ms / 1000))
  if (total < 60) return `${total}秒`
  const minutes = Math.floor(total / 60)
  const seconds = total % 60
  return `${minutes}分${String(seconds).padStart(2, '0')}秒`
}

/**
 * How old a transcript frame may be before the card stops drawing it. The PiP
 * uses the same 1500 ms bound; a frame older than that is not "what the agent
 * saw just now".
 */
export const INLINE_FRAME_STALE_MS = 1500

/** `true` while a frame may still be drawn as the current picture. */
export function frameWithinAge(
  capturedAtMs: number,
  now: number,
  maxAgeMs: number = INLINE_FRAME_STALE_MS,
): boolean {
  if (!Number.isFinite(capturedAtMs) || !Number.isFinite(now)) return false
  if (!Number.isFinite(maxAgeMs) || maxAgeMs < 0) return false
  return Math.abs(now - capturedAtMs) <= maxAgeMs
}

/** How long a turn has been going: live while open, final once it ends. */
export function elapsedMs(block: TurnBlock, now: number): number | null {
  if (block.startedAtMs === null) return null
  const end = block.endedAtMs === null ? now : block.endedAtMs
  return Math.max(0, end - block.startedAtMs)
}

/** The status as the card's caption reads it. */
export function cardStatusLabel(status: CuCardStatus): string {
  if (status === 'running') return '运行中'
  return status === 'ok' ? '已完成' : '失败'
}

/** The cache key for one turn's card. */
export function cardKey(session: string, turn: number): string {
  return `${session}\u0000${turn}`
}

/**
 * The turn a record belongs to.
 *
 * DSH `user/message` events do not carry `data.turn`, so a prompt can arrive
 * with `turn: null` even though `turn/start` and `turn/end` around it are
 * numbered. Notices without a turn stay ungrouped.
 */
function turnOf(
  row: TurnRecord,
  openTurn: number | null,
  nextTurn: number | null,
): number | null {
  if (row.turn !== null) return row.turn
  if (row.kind !== 'user_message' && row.kind !== 'assistant_message') return null
  return openTurn ?? nextTurn
}

/**
 * Group the flat record list into turns.
 *
 * Records without a turn number (notices) are ignored: the card is about one
 * turn, and a notice has none. A user or assistant message whose turn is
 * missing is attached to the open turn, or to the next numbered turn when the
 * page started mid-conversation. Assistant text is kept in order; the caller
 * decides how to place it around the card.
 */
export function groupTurns(rows: TurnRecord[]): TurnBlock[] {
  const ordered = [...rows].sort((left, right) => left.seq - right.seq)
  const nextNumbered: Array<number | null> = Array.from({ length: ordered.length }, () => null)
  let upcoming: number | null = null
  for (let index = ordered.length - 1; index >= 0; index -= 1) {
    const turn = ordered[index]?.turn ?? null
    if (turn !== null) upcoming = turn
    nextNumbered[index] = upcoming
  }

  const byTurn = new Map<number, TurnBlock>()
  let openTurn: number | null = null
  for (let index = 0; index < ordered.length; index += 1) {
    const row = ordered[index]
    if (row === undefined) continue
    if (row.kind === 'turn_start' && row.turn !== null) openTurn = row.turn
    const turn = turnOf(row, openTurn, nextNumbered[index] ?? null)
    if (row.kind === 'turn_end') openTurn = null
    if (turn === null) continue
    let block = byTurn.get(turn)
    if (block === undefined) {
      block = {
        turn,
        records: [],
        user: null,
        assistantText: [],
        tools: [],
        card: null,
        status: 'running',
        startedAtMs: null,
        endedAtMs: null,
        durationMs: null,
        running: false,
      }
      byTurn.set(turn, block)
    }
    block.records.push(row)
    switch (row.kind) {
      case 'user_message':
        block.user = row
        break
      case 'assistant_message':
        if (row.text !== null && row.text.trim() !== '') block.assistantText.push(row.text)
        break
      case 'tool_call':
        if (row.tool !== null && isComputerUseTool(row.tool.name)) {
          block.tools.push({
            turn,
            name: computerUseToolName(row.tool.name),
            summary: toolSummary(row.tool.name, row.tool.arguments),
            atMs: row.time,
          })
        }
        break
      case 'turn_start':
        block.startedAtMs = row.time
        break
      case 'turn_end':
        block.endedAtMs = row.time
        break
      default:
        break
    }
  }
  const blocks = [...byTurn.values()].sort((left, right) => left.turn - right.turn)
  for (const block of blocks) {
    block.running = block.endedAtMs === null
    block.durationMs =
      block.startedAtMs !== null && block.endedAtMs !== null
        ? Math.max(0, block.endedAtMs - block.startedAtMs)
        : null
    block.status = block.running ? 'running' : cardStatusOf(rows, block.turn)
  }
  return blocks
}

/** Keep the newest frame per turn; the card follows the latest action. */
export function upsertCard(store: Map<string, CuCard>, card: CuCard): void {
  const key = cardKey('', card.turn)
  const previous = store.get(key)
  if (previous === undefined || card.capturedAtMs >= previous.capturedAtMs) {
    store.set(key, card)
  }
}

/** The status a finished turn's card should carry. */
export function cardStatusOf(rows: TurnRecord[], turn: number): CuCardStatus {
  let status: CuCardStatus = 'ok'
  for (const row of rows) {
    if (row.turn !== turn || row.kind !== 'tool_result' || row.tool === null) continue
    if (!isComputerUseTool(row.tool.name)) continue
    // The badge follows the latest action, so a later result replaces an
    // earlier one instead of latching 'failed' for the whole turn.
    if (row.tool.output === null) continue
    status = looksLikeFailure(row.tool.output) ? 'failed' : 'ok'
  }
  return status
}

function looksLikeFailure(output: string): boolean {
  const head = output.trim().slice(0, 200).toLowerCase()
  return head.startsWith('error') || head.includes('"error"') || head.includes('denied')
}

function parseArguments(args: string | null): Record<string, unknown> | null {
  if (args === null || args.trim() === '') return null
  try {
    const value = JSON.parse(args) as unknown
    if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
      return value as Record<string, unknown>
    }
    return null
  } catch {
    return null
  }
}

function stringField(source: Record<string, unknown> | null, key: string): string | null {
  if (source === null) return null
  const value = source[key]
  return typeof value === 'string' && value !== '' ? value : null
}

function numberField(source: Record<string, unknown> | null, key: string): number | null {
  if (source === null) return null
  const value = source[key]
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function truncate(value: string, limit: number): string {
  return value.length <= limit ? value : `${value.slice(0, limit)}…`
}

/** The first non-blank line of a code argument, without its indentation. */
function firstLine(code: string): string | null {
  for (const line of code.split('\n')) {
    const trimmed = line.trim()
    if (trimmed !== '') return trimmed
  }
  return null
}
