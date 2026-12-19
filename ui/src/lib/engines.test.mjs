import assert from 'node:assert/strict'
import test from 'node:test'

import {
  DSH_PLUGIN_INSTALL_VERSION,
  DSH_PLUGIN_VERSION,
  dshPluginCommand,
  dshPluginProfile,
} from '../engines.ts'

test('linux installs into the web profile, the others into desktop', () => {
  assert.equal(dshPluginProfile('linux'), 'web')
  assert.equal(dshPluginProfile('macos'), 'desktop')
  assert.equal(dshPluginProfile('windows'), 'desktop')
})

test('the printed command names the profile and the published version', () => {
  assert.equal(
    dshPluginCommand('linux'),
    'dsh plugin --profile web add dsh-mizar@0.9.4',
  )
  assert.equal(
    dshPluginCommand('macos'),
    'dsh plugin --profile desktop add dsh-mizar@0.9.4',
  )
  assert.equal(
    dshPluginCommand('windows'),
    'dsh plugin --profile desktop add dsh-mizar@0.9.4',
  )
})

test('the compatibility floor stays at the kernel minimum', () => {
  assert.equal(DSH_PLUGIN_VERSION, '0.9.0')
  assert.notEqual(DSH_PLUGIN_INSTALL_VERSION, DSH_PLUGIN_VERSION)
})
