import assert from 'node:assert/strict'
import test from 'node:test'

import { groupTurns } from './computer-use-inline.ts'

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

test('a failed turn still shows the user prompt when DSH omitted data.turn', () => {
  // Old combo (DSH 0.3 + plugin 0.9.4) and new combo (DSH 0.4 + plugin 0.9.6)
  // both record `user/message` without a turn. The transcript used to keep only
  // the duration line.
  const blocks = groupTurns([
    record({ seq: 1, turn: 1, kind: 'turn_start', time: NOW }),
    record({
      seq: 2,
      turn: null,
      kind: 'user_message',
      time: NOW + 5,
      text: 'Reply with exactly: linux-latest-ok',
    }),
    record({ seq: 3, turn: 1, kind: 'turn_end', time: NOW + 8 }),
  ])
  assert.equal(blocks.length, 1)
  assert.equal(blocks[0]?.user?.text, 'Reply with exactly: linux-latest-ok')
  assert.deepEqual(blocks[0]?.assistantText, [])
})

test('a numbered user message still groups with its turn', () => {
  const blocks = groupTurns([
    record({ seq: 1, turn: 2, kind: 'user_message', text: 'second' }),
    record({ seq: 0, turn: null, kind: 'notice', text: 'ignored' }),
  ])
  assert.equal(blocks.length, 1)
  assert.equal(blocks[0]?.turn, 2)
  assert.equal(blocks[0]?.user?.text, 'second')
})
