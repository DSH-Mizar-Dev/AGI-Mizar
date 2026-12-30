import assert from 'node:assert/strict'
import test from 'node:test'

import {
  CU_CARD_EMPTY_H,
  CU_CARD_W,
  CU_TOOL_PREFIXES,
  cuCardSize,
  INLINE_FRAME_STALE_MS,
  cardKey,
  cardStatusLabel,
  cardStatusOf,
  computerUseToolName,
  elapsedMs,
  formatDuration,
  frameWithinAge,
  groupTurns,
  isComputerUseTool,
  toolSummary,
  upsertCard,
} from './computer-use-inline.ts'

const NOW = 1_700_000_000_000

function record(overrides = {}) {
  return {
    seq: 0,
    time: NOW,
    turn: 1,
    step: null,
    kind: 'step',
    text: null,
    tool: null,
    ...overrides,
  }
}

function toolRecord(name, args, overrides = {}) {
  return record({
    kind: 'tool_call',
    tool: { call_id: `call-${name}`, name, arguments: args, output: null },
    ...overrides,
  })
}

function resultRecord(name, output, overrides = {}) {
  return record({
    kind: 'tool_result',
    tool: { call_id: `call-${name}`, name, arguments: null, output },
    ...overrides,
  })
}

function card(overrides = {}) {
  return {
    turn: 1,
    windowId: 'window-1',
    appBundleId: 'com.apple.Safari',
    appName: 'Safari',
    src: 'data:image/jpeg;base64,AAAA',
    frameWidth: 800,
    frameHeight: 600,
    capturedAtMs: NOW,
    status: 'ok',
    ...overrides,
  }
}

test('recognises every Computer Use prefix and rejects ordinary tools', () => {
  assert.equal(isComputerUseTool('mcp__agi_mizar_computer_use__click'), true)
  assert.equal(isComputerUseTool('computer_use__click'), true)
  assert.equal(isComputerUseTool('agi_mizar_computer_use__click'), true)
  assert.equal(isComputerUseTool('computer-use__click'), true)
  assert.equal(isComputerUseTool('read_file'), false)
  assert.equal(isComputerUseTool(''), false)
  assert.equal(isComputerUseTool('computer_use'), false)
  assert.equal(isComputerUseTool('mcp__other_server__click'), false)
  assert.ok(CU_TOOL_PREFIXES.length > 0)
})

test('recognises the code-mode tool surface and summarises `js` by its first line', () => {
  assert.equal(isComputerUseTool('mcp__node_repl__js'), true)
  assert.equal(isComputerUseTool('mcp__node_repl__js_reset'), true)
  assert.equal(isComputerUseTool('mcp__node_repl__turn_ended'), true)
  assert.equal(isComputerUseTool('js'), true)
  assert.equal(isComputerUseTool('js_reset'), true)
  assert.equal(isComputerUseTool('turn_ended'), true)
  assert.equal(isComputerUseTool('mcp__node_repl__js_add_node_module_dir'), false)
  assert.equal(isComputerUseTool('mcp__other_server__js'), false)

  assert.equal(computerUseToolName('mcp__node_repl__js'), 'js')
  assert.equal(
    toolSummary('mcp__node_repl__js', JSON.stringify({ code: '  const app = await cua.getAppState()\nclick(1, 2)' })),
    '运行代码 · const app = await cua.getAppState()',
  )
  assert.equal(toolSummary('mcp__node_repl__js', JSON.stringify({ code: '\n\n  ' })), '运行代码')
  assert.equal(toolSummary('mcp__node_repl__js', null), '运行代码')
  assert.equal(toolSummary('mcp__node_repl__js_reset', '{}'), '重置代码环境')
  assert.equal(toolSummary('mcp__node_repl__turn_ended', '{}'), '结束本轮')
})

test('strips the MCP prefix and leaves unknown names alone', () => {
  assert.equal(computerUseToolName('mcp__agi_mizar_computer_use__click'), 'click')
  assert.equal(computerUseToolName('mcp__agi_mizar_computer_use__get_app_state'), 'get_app_state')
  assert.equal(computerUseToolName('computer_use__type_text'), 'type_text')
  assert.equal(computerUseToolName('agi_mizar_computer_use__press_key'), 'press_key')
  assert.equal(computerUseToolName('computer-use__scroll'), 'scroll')
  assert.equal(computerUseToolName('read_file'), 'read_file')
})

test('summarises each Computer Use tool as one readable line', () => {
  const list = 'mcp__agi_mizar_computer_use__list_apps'
  const state = 'mcp__agi_mizar_computer_use__get_app_state'
  const click = 'mcp__agi_mizar_computer_use__click'
  const type = 'mcp__agi_mizar_computer_use__type_text'
  const key = 'mcp__agi_mizar_computer_use__press_key'
  const scroll = 'mcp__agi_mizar_computer_use__scroll'

  assert.equal(toolSummary(list, null), '列出应用')
  assert.equal(
    toolSummary(state, JSON.stringify({ appBundleId: 'com.apple.Safari' })),
    '查看 com.apple.Safari 窗口',
  )
  assert.equal(toolSummary(state, JSON.stringify({ app: 'Safari' })), '查看 Safari 窗口')
  assert.equal(toolSummary(click, JSON.stringify({ x: 10, y: 20 })), '点击 (10, 20)')
  assert.equal(toolSummary(type, JSON.stringify({ text: '你好' })), '输入 “你好”')
  assert.equal(toolSummary(type, JSON.stringify({ text: 'a'.repeat(40) })), `输入 “${'a'.repeat(24)}…”`)
  assert.equal(toolSummary(key, JSON.stringify({ key: 'Enter' })), '按键 Enter')
  assert.equal(toolSummary(scroll, JSON.stringify({ direction: 'down', pages: 2 })), '滚动')
})

test('falls back to a neutral summary for null, broken, or incomplete arguments', () => {
  const state = 'mcp__agi_mizar_computer_use__get_app_state'
  const click = 'mcp__agi_mizar_computer_use__click'
  const type = 'mcp__agi_mizar_computer_use__type_text'
  const key = 'mcp__agi_mizar_computer_use__press_key'

  for (const args of [null, '', '   ', '{not json', 'null', '[]', '"text"', '42']) {
    assert.equal(toolSummary(state, args), '查看窗口')
    assert.equal(toolSummary(click, args), '点击')
    assert.equal(toolSummary(type, args), '输入文本')
    assert.equal(toolSummary(key, args), '按键')
  }

  assert.equal(toolSummary(state, JSON.stringify({})), '查看窗口')
  assert.equal(toolSummary(click, JSON.stringify({ x: 10 })), '点击')
  assert.equal(toolSummary(click, JSON.stringify({ x: '10', y: '20' })), '点击')
  assert.equal(toolSummary(type, JSON.stringify({ text: '' })), '输入文本')
  assert.equal(toolSummary(key, JSON.stringify({ key: 7 })), '按键')
  assert.equal(toolSummary('mcp__agi_mizar_computer_use__mystery', '{}'), 'mystery')
})

test('formats a duration in seconds and whole minutes', () => {
  assert.equal(formatDuration(0), '0秒')
  assert.equal(formatDuration(999), '1秒')
  assert.equal(formatDuration(59_000), '59秒')
  assert.equal(formatDuration(60_000), '1分00秒')
  assert.equal(formatDuration(123_000), '2分03秒')
})

test('shows a user message whose DSH event carried no turn number', () => {
  // DSH `user/message` is a UserMessage and has no `data.turn`. The surrounding
  // turn/start and turn/end still number the turn, including when the model
  // never replied.
  const blocks = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: NOW }),
    record({
      seq: 1,
      turn: null,
      kind: 'user_message',
      time: NOW + 10,
      text: 'Reply with exactly: linux-031-ok. Do workspace',
    }),
    record({ seq: 2, turn: 1, kind: 'turn_end', time: NOW + 20 }),
  ])
  assert.equal(blocks.length, 1)
  assert.equal(blocks[0].user?.text, 'Reply with exactly: linux-031-ok. Do workspace')
  assert.equal(blocks[0].startedAtMs, NOW)
  assert.equal(blocks[0].endedAtMs, NOW + 20)
  assert.equal(blocks[0].assistantText.length, 0)
})

test('attaches a turn-less prompt that arrived before its turn_start in the page', () => {
  const blocks = groupTurns([
    record({
      seq: 1,
      turn: null,
      kind: 'user_message',
      time: NOW,
      text: 'hello',
    }),
    record({ seq: 2, turn: 3, kind: 'turn_start', time: NOW + 10 }),
    record({ seq: 3, turn: 3, kind: 'turn_end', time: NOW + 20 }),
  ])
  assert.equal(blocks.length, 1)
  assert.equal(blocks[0].turn, 3)
  assert.equal(blocks[0].user?.text, 'hello')
})

test('groups records into turns, sorted by turn, ignoring notices', () => {
  const blocks = groupTurns([
    record({ seq: 4, turn: 2, kind: 'user_message', time: NOW + 400, text: 'second' }),
    record({ seq: 0, turn: null, kind: 'notice', time: NOW - 100, text: 'ignored' }),
    record({ seq: 3, turn: 1, kind: 'user_message', time: NOW + 300, text: 'first' }),
    record({ seq: 5, turn: 1, kind: 'assistant_message', time: NOW + 500, text: 'late' }),
  ])
  assert.deepEqual(
    blocks.map((block) => block.turn),
    [1, 2],
  )
  assert.equal(blocks[0].user?.text, 'first')
  assert.equal(blocks[0].assistantText[0], 'late')
  assert.equal(blocks[1].user?.text, 'second')
  assert.equal(
    blocks.some((block) => block.records.some((row) => row.kind === 'notice')),
    false,
  )
})

test('keeps user message and assistant text in transcript order', () => {
  const blocks = groupTurns([
    record({ seq: 1, turn: 1, kind: 'user_message', text: '做到哪了？' }),
    record({ seq: 2, turn: 1, kind: 'assistant_message', text: '先读文件' }),
    record({ seq: 3, turn: 1, kind: 'assistant_message', text: '   ' }),
    record({ seq: 4, turn: 1, kind: 'assistant_message', text: null }),
    record({ seq: 5, turn: 1, kind: 'assistant_message', text: '再写测试' }),
  ])
  assert.equal(blocks.length, 1)
  assert.equal(blocks[0].user?.seq, 1)
  assert.deepEqual(blocks[0].assistantText, ['先读文件', '再写测试'])
  assert.deepEqual(
    blocks[0].records.map((row) => row.seq),
    [1, 2, 3, 4, 5],
  )
})

test('turn_start plus turn_end yields a duration; an open turn is running', () => {
  const done = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: 1_000 }),
    record({ seq: 1, turn: 1, kind: 'tool_call', time: 1_400 }),
    record({ seq: 2, turn: 1, kind: 'turn_end', time: 42_000 }),
  ])[0]
  assert.equal(done.startedAtMs, 1_000)
  assert.equal(done.endedAtMs, 42_000)
  assert.equal(done.durationMs, 41_000)
  assert.equal(done.running, false)

  const open = groupTurns([record({ seq: 0, turn: 2, kind: 'turn_start', time: 5_000 })])[0]
  assert.equal(open.startedAtMs, 5_000)
  assert.equal(open.endedAtMs, null)
  assert.equal(open.durationMs, null)
  assert.equal(open.running, true)

  const endOnly = groupTurns([record({ seq: 0, turn: 3, kind: 'turn_end', time: 9_000 })])[0]
  assert.equal(endOnly.endedAtMs, 9_000)
  assert.equal(endOnly.durationMs, null)
  assert.equal(endOnly.running, false)
})

test('a running turn keeps counting instead of waiting for turn_end', () => {
  const blocks = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: 1_000 }),
    resultRecord('mcp__agi_mizar_computer_use__click', '{"ok":true}', { time: 2_000 }),
  ])
  assert.equal(blocks[0].running, true)
  assert.equal(elapsedMs(blocks[0], 6_000), 5_000)

  const done = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: 1_000 }),
    record({ seq: 1, turn: 1, kind: 'turn_end', time: 4_500 }),
  ])[0]
  // A finished turn ignores the wall clock: its duration is final.
  assert.equal(elapsedMs(done, 60_000), 3_500)
  assert.equal(elapsedMs(groupTurns([record({ turn: 1, kind: 'turn_end', time: 9 })] )[0], 10), null)
})

test('a frame older than the PiP gate is not the current picture', () => {
  const now = 1_700_000_000_000
  assert.equal(INLINE_FRAME_STALE_MS, 1500)
  assert.equal(frameWithinAge(now - 0, now), true)
  assert.equal(frameWithinAge(now - 1500, now), true)
  assert.equal(frameWithinAge(now - 1501, now), false)
  assert.equal(frameWithinAge(now - 60_000, now), false)
  assert.equal(frameWithinAge(Number.NaN, now), false)
  assert.equal(frameWithinAge(now, Number.NaN), false)
  assert.equal(frameWithinAge(now, now, -1), false)
})

test('the turn carries a badge state and a caption label', () => {
  const ok = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: 1_000 }),
    resultRecord('mcp__agi_mizar_computer_use__click', '{"ok":true}', { time: 2_000 }),
    record({ seq: 2, turn: 1, kind: 'turn_end', time: 3_000 }),
  ])[0]
  assert.equal(ok.status, 'ok')

  const failed = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: 1_000 }),
    resultRecord('mcp__agi_mizar_computer_use__click', 'Error: denied', { time: 2_000 }),
    record({ seq: 2, turn: 1, kind: 'turn_end', time: 3_000 }),
  ])[0]
  assert.equal(failed.status, 'failed')

  const running = groupTurns([record({ seq: 0, turn: 4, kind: 'turn_start', time: 1_000 })])[0]
  assert.equal(running.status, 'running')
  assert.equal(cardStatusLabel('running'), '运行中')
  assert.equal(cardStatusLabel('ok'), '已完成')
  assert.equal(cardStatusLabel('failed'), '失败')
})

test('only Computer Use tool calls become tool lines', () => {
  const blocks = groupTurns([
    record({ seq: 0, turn: 1, kind: 'turn_start', time: NOW }),
    record({
      seq: 1,
      turn: 1,
      kind: 'tool_call',
      time: NOW + 10,
      tool: { call_id: 'call-1', name: 'read_file', arguments: '{"path":"a"}', output: null },
    }),
    toolRecord('mcp__agi_mizar_computer_use__click', JSON.stringify({ x: 1, y: 2 }), {
      seq: 2,
      time: NOW + 20,
    }),
  ])[0]
  assert.equal(blocks.records.length, 3)
  assert.equal(blocks.tools.length, 1)
  assert.deepEqual(blocks.tools[0], {
    turn: 1,
    name: 'click',
    summary: '点击 (1, 2)',
    atMs: NOW + 20,
  })
})

test('upsertCard keeps the newest frame for a turn', () => {
  const store = new Map()
  const oldFrame = card({ capturedAtMs: NOW })
  const newFrame = card({ capturedAtMs: NOW + 500, src: 'data:image/jpeg;base64,BBBB' })

  upsertCard(store, oldFrame)
  assert.equal(store.size, 1)
  upsertCard(store, newFrame)
  assert.equal(store.size, 1)
  assert.equal(store.get(cardKey('', 1)).src, 'data:image/jpeg;base64,BBBB')

  upsertCard(store, card({ capturedAtMs: NOW + 100, src: 'data:image/jpeg;base64,CCCC' }))
  assert.equal(store.get(cardKey('', 1)).src, 'data:image/jpeg;base64,BBBB')

  upsertCard(store, card({ turn: 2, capturedAtMs: NOW + 50 }))
  assert.equal(store.size, 2)
  assert.equal(store.get(cardKey('', 2)).turn, 2)
})

test('cardStatusOf is failed for Error output or a denial and ok otherwise', () => {
  const click = 'mcp__agi_mizar_computer_use__click'
  assert.equal(
    cardStatusOf([resultRecord(click, 'Error: window not found')], 1),
    'failed',
  )
  assert.equal(cardStatusOf([resultRecord(click, '  error: no such window')], 1), 'failed')
  assert.equal(
    cardStatusOf([resultRecord(click, '{"error":"app not running"}')], 1),
    'failed',
  )
  assert.equal(
    cardStatusOf([resultRecord(click, 'Permission denied while capturing')], 1),
    'failed',
  )
  assert.equal(cardStatusOf([resultRecord(click, '{"ok":true}')], 1), 'ok')
  assert.equal(cardStatusOf([resultRecord(click, null)], 1), 'ok')
  assert.equal(cardStatusOf([], 1), 'ok')

  // The badge follows the turn's last Computer Use result, like the card's
  // "最近一次动作" rule: a retry that succeeds clears an earlier failure.
  assert.equal(
    cardStatusOf(
      [resultRecord(click, 'Error: transient'), resultRecord(click, '{"ok":true}')],
      1,
    ),
    'ok',
  )
  assert.equal(
    cardStatusOf(
      [resultRecord(click, '{"ok":true}'), resultRecord(click, 'Permission denied')],
      1,
    ),
    'failed',
  )

  // A result for another turn or a non-Computer-Use tool does not leak in.
  assert.equal(
    cardStatusOf(
      [
        resultRecord(click, 'Error: other turn', { turn: 2 }),
        resultRecord('read_file', 'Error: not a CU tool'),
      ],
      1,
    ),
    'ok',
  )
})

test('内联卡保持被控窗口的形状，并拒绝非有限值', () => {
  // 计算器 230×408：塞进 177×160 的框，出来是窄条
  assert.deepEqual(cuCardSize({ frameWidth: 230, frameHeight: 408 }), { w: 90, h: 160 })
  // Safari 1710×1001：接近满宽
  assert.deepEqual(cuCardSize({ frameWidth: 1710, frameHeight: 1001 }), { w: 177, h: 104 })
  // 空帧 / 非法帧都退回空态尺寸，绝不能是 NaN 或 0（那会让卡片整个消失）
  assert.deepEqual(cuCardSize(null), { w: CU_CARD_W, h: CU_CARD_EMPTY_H })
  assert.deepEqual(cuCardSize({ frameWidth: 0, frameHeight: 900 }), { w: CU_CARD_W, h: CU_CARD_EMPTY_H })
  assert.deepEqual(cuCardSize({ frameWidth: NaN, frameHeight: 900 }), { w: CU_CARD_W, h: CU_CARD_EMPTY_H })
})
