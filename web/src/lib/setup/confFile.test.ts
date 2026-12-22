import assert from 'node:assert/strict'
import test from 'node:test'
import { importedSettings, parseConfFile } from './confFile.ts'

test('a .conf file reads its export lines, with legacy keys renamed', () => {
  const parsed = parseConfFile([
    '# a comment',
    "export CAM_SIZE='40G'",
    '# export MUSIC_SIZE=\'4G\'',
    'export camsize=30G',
    'export archiveserver=nas.local',
    "export NOTIFICATION_TITLE='it'\\''s'",
  ].join('\n'))
  assert.deepEqual(parsed, { CAM_SIZE: '40G', camsize: '30G', ARCHIVE_SERVER: 'nas.local', NOTIFICATION_TITLE: "it's" })
})

test('an imported file leaves the prepared USB drive alone', () => {
  const file = { INCREASE_ROOT_SIZE: '5G', CAM_SIZE: '30G', REMOVABLE_USB_DRIVE: 'false', USB_CAM_SIZE: '900G', USB_STORE_FS_UUID: 'old', USB_STORE_ID: 'old' }
  assert.deepEqual(importedSettings(file, { USB_STORE_FS_UUID: 'u', USB_STORE_ID: 'i' }), { CAM_SIZE: '30G' })
  const { INCREASE_ROOT_SIZE: _, ...rest } = file
  assert.deepEqual(importedSettings(file, {}), rest)
})
