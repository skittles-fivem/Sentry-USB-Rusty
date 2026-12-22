import assert from "node:assert/strict"
import test from "node:test"
import { clockPosition } from "./clipEvent.ts"
import { formatClipSpan } from "./clipTime.ts"

const stamps = ["2026-12-10_07-00-41", "2026-12-10_07-01-41", "2026-12-10_14-12-00"]
const lengths = [60, 60, 60]
const clockAt = (time: string) => {
  const at = clockPosition(time, stamps, lengths)
  return at && [at.global, new Date(at.ms).toISOString().slice(11, 19), at.exact]
}

test("a clock time is found in a day of clips", () => {
  assert.deepEqual(clockAt("07:02"), [79, "07:02:00", true])
  // Recorded only from 41 seconds into that minute.
  assert.deepEqual(clockAt("07:00"), [0, "07:00:41", true])
})

test("a time that was not recorded goes to the nearest one and says so", () => {
  assert.deepEqual(clockAt("14:35"), [120, "14:12:00", false])
  assert.deepEqual(clockAt("12:00"), [120, "14:12:00", false])
  assert.deepEqual(clockAt("03:00"), [0, "07:00:41", false])
  assert.equal(clockAt(""), null)
})

test("a time past midnight is found in a clip that began before it", () => {
  const night = ["2026-12-10_23-59-30", "2026-12-11_00-00-30"]
  assert.deepEqual(clockPosition("00:00", night, [60, 60]), { global: 30, ms: Date.UTC(2026, 11, 11), exact: true })
})

test("a clip row says what it covers, counting each minute once", () => {
  const files = ["2026-12-10_07-00-41-front.mp4", "2026-12-10_07-00-41-back.mp4", "2026-12-10_16-59-00-front.mp4", "event.json"]
  assert.equal(formatClipSpan(files, true, "en-US").replace(/\u202f/g, " "), "7:00 AM to 4:59 PM, about 2 min")
  assert.equal(formatClipSpan(files, false), "about 2 min")
  assert.equal(formatClipSpan(["odd.mp4"], false), "1 file")
})
