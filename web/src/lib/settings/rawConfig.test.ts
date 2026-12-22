import assert from "node:assert/strict"
import test from "node:test"
import { rawConfigEdits } from "./rawConfig.ts"

test("the file editor sends only what was edited, and stages what needs a setup run", () => {
  const before = {
    CAM_SIZE: { value: "128G", active: true }, ARCHIVE_DELAY: { value: "20", active: true },
    CPU_GOVERNOR: { value: "ondemand", active: true }, MY_KEY: { value: "1", active: false }, BLE_KEEP_AWAKE_ENABLED: { value: "true", active: true },
  }
  assert.deepEqual(rawConfigEdits(before, before), { save: {}, stage: {} })
  assert.deepEqual(rawConfigEdits(before, {
    CAM_SIZE: { value: "64G", active: true }, ARCHIVE_DELAY: { value: "20", active: false },
    MY_KEY: { value: "1", active: true }, BLE_KEEP_AWAKE_ENABLED: { value: "false", active: true },
  }), {
    save: { ARCHIVE_DELAY: "", CPU_GOVERNOR: "", MY_KEY: "1", BLE_KEEP_AWAKE_ENABLED: "false" },
    stage: { CAM_SIZE: "64G" },
  })
  // Setup-only settings the other pages don't show are not just "Saved" either.
  assert.deepEqual(rawConfigEdits(before, { ...before, SAMBA_ENABLED: { value: "true", active: true }, UPGRADE_PACKAGES: { value: "true", active: true } }),
    { save: {}, stage: { SAMBA_ENABLED: "true", UPGRADE_PACKAGES: "true" } })
  assert.deepEqual(rawConfigEdits(before, { ...before, MY_KEY: { value: "2", active: false } }), { save: {}, stage: {} })
})
