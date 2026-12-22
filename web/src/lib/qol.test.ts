import assert from "node:assert/strict"
import test from "node:test"
import { firstPart } from "./firstPart.ts"
import { speedMeaning } from "./speedMeaning.ts"
import { clockOrDay } from "./when.ts"

test("a long sound is cut to its first seconds and fades out at the end only", () => {
  const cut = firstPart(new Float32Array(1000).fill(1), 100, 5)
  assert.equal(cut.length, 500)
  assert.equal(cut[0], 1)
  assert.equal(cut[490], 1)
  assert.equal(cut[499], 0)
  const short = new Float32Array(300).fill(1)
  assert.equal(firstPart(short, 100, 5), short)
})

test("a time names its day only when that is not today", () => {
  const now = new Date(2026, 11, 22, 20, 0).getTime()
  assert.doesNotMatch(clockOrDay(new Date(2026, 11, 22, 18, 40).getTime(), now), /22/)
  assert.match(clockOrDay(new Date(2026, 11, 19, 18, 40).getTime(), now), /19/)
})

test("a speed is put in words", () => {
  assert.match(speedMeaning(90), /every camera at once\.$/)
  assert.match(speedMeaning(20), /one camera/)
  assert.match(speedMeaning(3), /Move closer/)
})
