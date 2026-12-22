import assert from "node:assert/strict"
import test from "node:test"
import { processProgressText, processResultText } from "./driveProcessing.ts"

test("processing says how far it is and what it found", () => {
  assert.equal(processProgressText(120, 900, 880), "120 of 900 clips, about 15 min left")
  assert.equal(processProgressText(0, 900, null), "0 of 900 clips")
  assert.equal(processProgressText(890, 900, 20), "890 of 900 clips, less than a minute left")
  assert.deepEqual(processResultText({ status: "complete", processed: 42, errorCount: 0 }), { text: "Done: 42 clips read.", failed: false })
  assert.equal(processResultText({ status: "complete", processed: 0, errorCount: 0 }).text, "Nothing new to process.")
  assert.deepEqual(processResultText({ status: "complete", processed: 9, errorCount: 3, errors: ["a.mp4: no moov box"] }), { text: "Finished with 3 errors. First: a.mp4: no moov box.", failed: true })
  assert.equal(processResultText({ status: "complete" }).text, "Processing finished.")
  assert.equal(processResultText({ status: "error" }).failed, true)
})
