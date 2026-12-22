import assert from "node:assert/strict"
import test from "node:test"
import { archiveStateLines } from "./archiveState.ts"

const now = new Date(2026, 11, 22, 20, 0, 0)
const at = (h: number, m: number) => Math.floor(new Date(2026, 11, 22, h, m).getTime() / 1000)
const text = (state: Parameters<typeof archiveStateLines>[0]) => archiveStateLines(state, now).map((line) => line.text.replace(/\u202f/g, " "))

test("says how the last archive went and what it waits for", () => {
  assert.deepEqual(archiveStateLines(null), [])
  assert.deepEqual(archiveStateLines(undefined), [])
  const ok = { result: "ok", finished_unix: at(18, 42), files_archived: 312, files_left: 0 }
  assert.deepEqual(text({ wait: "home", since: 1, until: null, last: ok }), ["Last archive: today 6:42 PM, 312 files copied"])
  assert.match(text({ wait: "away", since: 1, until: null, last: ok })[1], /^The archive server does not answer\. Archiving starts by itself when it does\.$/)
  const failed = { result: "failed", finished_unix: at(19, 55), files_archived: 10, files_left: 5 }
  assert.deepEqual(text({ wait: "retry", since: 1, until: at(20, 4), last: failed }), [
    "Last archive failed today 7:55 PM: 10 files copied, 5 left", "Trying again at 8:04 PM.",
  ])
  // A retry time that has passed is not shown as if it were still to come.
  assert.equal(text({ wait: "retry", since: 1, until: at(19, 59), last: failed })[1], "Trying again shortly.")
  // Failed before it got to the clips: no made-up counts.
  assert.equal(text({ wait: "full", since: 1, until: null, last: { ...failed, files_archived: 0, files_left: null } })[0], "Last archive failed today 7:55 PM")
  assert.match(text({ wait: "full", since: 1, until: null, last: failed })[1], /full.*tap Archive now/)
  const away = archiveStateLines({ wait: "away", since: 1, until: null, last: ok }, now, "HomeWiFi")
  assert.match(away[1].text, /The Pi is on Wi-Fi “HomeWiFi”\. If that is home, check that the server is on\.$/)
  assert.deepEqual(text({ wait: "starting", since: 1, until: null, last: null }), ["No archive has run yet."])
})

test("a failed archive says why and links to the log; a drive-off is not a fault", () => {
  const failed = { result: "failed", finished_unix: at(16, 30), files_archived: 312, files_left: 40 }
  const last = (reason: string, wait = "retry", patch = {}) => {
    const line = archiveStateLines({ wait, since: 1, until: null, last: { ...failed, reason, ...patch } }, now)[0]
    return { ...line, text: line.text.replace(/\u202f/g, " "), links: line.links?.map((link) => link.label) }
  }
  assert.deepEqual(last("connect_failed", "retry", { files_archived: 0, files_left: null }), {
    tone: "error", links: ["Test connection", "Open log"],
    text: "Last archive failed today 4:30 PM: the Pi could not open the share. Check the share name, user name and password.",
  })
  assert.deepEqual(last("copy_failed"), {
    tone: "error", links: ["Open log"],
    text: "Last archive failed today 4:30 PM: the copy stopped with an error. 312 files copied, 40 left",
  })
  assert.match(last("full", "away").text, /: the archive server is full\. 312/)
  assert.doesNotMatch(last("full", "full").text, /is full/)
  assert.deepEqual(last("link_lost", "away"), {
    tone: "muted", links: undefined,
    text: "Last archive stopped today 4:30 PM when the server went out of reach: 312 files copied, 40 left. The rest follows next time.",
  })
  assert.match(last("link_lost", "away", { files_left: null }).text, /out of reach\. The rest/)
  assert.equal(last("link_switch").tone, "muted")
})
