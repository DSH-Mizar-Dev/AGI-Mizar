import assert from 'node:assert/strict'
import test from 'node:test'
import {
  collectPendingUpdates,
  orderReleaseNotesNewestFirst,
  serialUpdateOrder,
  versionIsNewer,
} from './software-updates.ts'

function snapshot() {
  return {
    onboarding: { done: true },
    narrator: {
      tier: 'mizarllm',
      cloudEndpoint: '',
      cloudModel: '',
      cloudApiKeySet: false,
    },
    model: {
      installed: [{ id: 'mizar', version: '0.4.0', path: '', size_bytes: 1 }],
      active: null,
      previous: null,
      runtime: { state: 'stopped', port: null, detail: null },
      download: null,
    },
    modelCheck: {
      installed: '0.4.0',
      latest: {
        id: 'mizar',
        version: '0.4.3',
        url: 'https://modelscope.example/model.gguf',
        sha256: null,
        size_bytes: 740_000_000,
        newer: true,
      },
      error: null,
      releaseNotes: [
        { version: '0.4.1', body: 'First' },
        { version: '0.4.3', body: 'Third' },
        { version: '0.4.2', body: 'Second' },
      ],
      lastChecked: 1,
    },
    appUpdate: {
      current: '0.4.0',
      latest: '0.4.3',
      available: true,
      installable: true,
      release_url: 'https://example.com/release',
      error_code: null,
      error: null,
      supported: true,
      release_notes: [],
    },
    dshPlugin: {
      installed: '1.0.0',
      latest: '1.1.0',
      minimum: '1.0.0',
      updateAvailable: true,
      profile: 'default',
      cli: true,
      error: null,
      lastChecked: 1,
    },
    skippedUpdates: { app: null, model: null, dshPlugin: null },
    engines: [
      {
        engine: 'dsh',
        connected: true,
        available: true,
        configured: true,
        engaged: true,
        capabilities: {
          attachments: false,
          file_preview: false,
          fork: false,
          archive: false,
          activity: false,
          balance: false,
          models: false,
          permissions: false,
        },
        detail: null,
        sessions: 0,
      },
    ],
  }
}

test('the local model offer is gated for cloud and uninstalled setups', () => {
  const state = snapshot()
  assert.equal(
    collectPendingUpdates({ ...state, narrator: { ...state.narrator, tier: 'cloud' } }).some(
      (item) => item.kind === 'model',
    ),
    false,
  )
  assert.equal(
    collectPendingUpdates({
      ...state,
      model: { ...state.model, installed: [] },
    }).some((item) => item.kind === 'model'),
    false,
  )
})

test('persisted skips hide equal and older offers but a newer release reappears', () => {
  const state = snapshot()
  state.skippedUpdates = { app: '0.4.3', model: '0.4.2', dshPlugin: '1.1.0' }
  assert.deepEqual(
    collectPendingUpdates(state).map((item) => item.kind),
    ['model'],
  )
  state.modelCheck.latest.version = '0.4.4'
  assert.deepEqual(
    collectPendingUpdates(state).map((item) => item.kind),
    ['model'],
  )
  assert.equal(versionIsNewer('1.10.0', '1.9.0'), true)
  assert.equal(versionIsNewer('0.4.3', '0.4.3'), false)
})

test('serial update order excludes non-installable items and keeps the app last', () => {
  const items = collectPendingUpdates(snapshot())
  assert.deepEqual(serialUpdateOrder(items), ['dshPlugin', 'model', 'app'])
  assert.deepEqual(
    serialUpdateOrder(items.map((item) => ({ ...item, installable: item.kind !== 'model' }))),
    ['dshPlugin', 'app'],
  )
})

test('release-note ordering is descending across skipped versions', () => {
  const model = collectPendingUpdates(snapshot()).find((item) => item.kind === 'model')
  assert.ok(model)
  assert.deepEqual(
    orderReleaseNotesNewestFirst(model.releaseNotes).map((note) => note.version),
    ['0.4.3', '0.4.2', '0.4.1'],
  )
})
