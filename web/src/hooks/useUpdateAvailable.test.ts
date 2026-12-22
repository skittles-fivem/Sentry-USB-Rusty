import assert from "node:assert/strict"
import test from "node:test"
import { updateOnOffer } from "./useUpdateAvailable.ts"

test("a waiting test build counts as an update", () => {
  assert.deepEqual(updateOnOffer({
    update_available: false, latest_version: "v3.27.0", stable: { available: false, version: "v3.27.0" },
    prerelease: { available: true, version: "v3.28.10-test.71" },
  }), { available: true, latestVersion: "v3.28.10-test.71" })
  assert.deepEqual(updateOnOffer({ update_available: true, latest_version: "v4.0.0", prerelease: { available: true, version: "v3.28.10-test.71" } }),
    { available: true, latestVersion: "v4.0.0" })
  assert.equal(updateOnOffer({ prerelease: { available: false, version: "v3.28.10-test.70" } }).available, false)
  assert.equal(updateOnOffer({}).available, false)
})
