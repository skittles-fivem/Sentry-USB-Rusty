/** The words of the Pi log page (D.8 entries as text). */

/** Why an auto-relock was dropped (D.8 `relock` `dropped`, I.6). */
const DROPPED: Record<string, string> = {
  master_off: "car control was turned off",
  unpaired: "the Pi was unpaired",
  restart: "the Pi restarted too long ago to finish it",
}

/** The words for the D.8 `what` values of `kill` and `pair`. */
const WHAT: Record<string, Record<string, string>> = {
  kill: { master_off: "car control turned off", unpaired: "unpaired", cancel: "cancelled", queue_dropped: "queued edits dropped" },
  pair: { paired: "paired", unpaired: "unpaired", pi_key_new: "new Pi key", reset: "local reset" },
}

function parse(line: string): Record<string, unknown> | null {
  try {
    const entry: unknown = JSON.parse(line)
    return entry && typeof entry === "object" && !Array.isArray(entry) ? entry as Record<string, unknown> : null
  } catch {
    return null
  }
}

/** The red line of a `relock` entry whose watch was dropped, else null. */
export function droppedRelock(line: string): string | null {
  const entry = parse(line)
  if (entry?.kind !== "relock" || typeof entry.dropped !== "string") return null
  const why = DROPPED[entry.dropped] ?? entry.dropped
  return `Auto-relock dropped; the car may be unlocked (${why})`
}

/** The signed commands whose name does not read well with its dashes gone. */
const VERBS: Record<string, string> = {
  "sched-add": "add schedule", "sched-edit": "edit schedule", "sched-delete": "delete schedule",
  "warmup-set": "change battery warm-up", "warmup-test-start": "start battery warm-up test", "warmup-test-stop": "stop battery warm-up test",
  "charge-start": "start charging", "charge-stop": "stop charging", "set-charge-limit": "set charge limit", "set-charging-amps": "set charging amps",
  "climate-on": "climate on", "climate-off": "climate off", "climate-set-temp": "set temperature",
  "sentry-on": "Sentry Mode on", "sentry-off": "Sentry Mode off", "wake": "wake the car", "flash": "flash lights", "honk": "honk",
  "trunk-open": "open trunk", "trunk-close": "close trunk", "frunk-open": "open frunk", "remote-start": "remote start",
  "charge-port-open": "open charge port", "charge-port-close": "close charge port", "windows-vent": "vent windows", "windows-close": "close windows",
}

/** The D.6 result codes in words; `ok` needs none. */
const CODES: Record<string, string> = {
  already: "already so", expired: "too late", precondition: "not possible now", cancelled: "cancelled", ble_down: "no Bluetooth connection to the car",
  ble_error: "Bluetooth error", car_refused: "the car refused", gear_unknown: "gear unknown", not_in_park: "not in Park", timeout: "the car did not answer",
  wake_failed: "the car did not wake", changed_on_pi: "changed on the Pi meanwhile", no_session: "no connection to the car", unknown_verb: "unknown command",
  bad_args: "not a valid command", clock_unsynced: "the Pi's clock is not set", clock_skew: "clocks differ", busy: "busy", internal: "internal error",
  group_off: "this kind of command is off", control_off: "car control is off", car_code_needed: "a car code is needed", car_code_wrong: "wrong car code",
  car_code_locked: "car codes are locked", rate_limited: "too many commands", blocked_verb: "blocked command", tier_too_low: "not allowed for this person",
}

const ORIGINS: Record<string, string> = { sm: "in Sentry Mate", pi: "on this Pi", car: "in the car", app: "in the Tesla app" }

const CAR_CODE: Record<string, string> = {
  slot_added: "car code added", slot_removed: "car code removed", locked: "car codes locked after wrong tries", switch_on: "car codes required", switch_off: "car codes not required",
}

export interface LogSummary { text: string; failed: boolean }

/** An outcome, as "done" or "failed: not in Park". */
function outcome(status: unknown, code: unknown): LogSummary {
  const why = typeof code === "string" && code !== "ok" ? CODES[code] ?? code : null
  if (status === "done") return { text: why ? `done (${why})` : "done", failed: false }
  const word = status === "refused" || status === "failed" ? "failed" : String(status ?? "no result")
  return { text: why && why !== word ? `${word}: ${why}` : word, failed: status !== "cancelled" && status !== "accepted" }
}

/**
 * One entry in plain words, or null for a kind that has none (its fields are
 * shown then). What is left out here is in the raw line.
 */
export function summary(line: string): LogSummary | null {
  const entry = parse(line)
  if (!entry) return null
  const what = typeof entry.what === "string" ? entry.what : ""
  switch (entry.kind) {
    case "cmd": {
      if (entry.status === undefined) return null
      const verb = typeof entry.verb === "string" ? VERBS[entry.verb] ?? entry.verb.replace(/-/g, " ") : "command"
      const result = outcome(entry.status, entry.code)
      const by = typeof entry.actor === "string" ? `, asked by ${entry.actor}` : ""
      return { text: `${verb.charAt(0).toUpperCase()}${verb.slice(1)}: ${result.text}${by}`, failed: result.failed }
    }
    case "sched": {
      const items = Array.isArray(entry.items_changed) ? entry.items_changed.length : 0
      const where = typeof entry.origin === "string" ? ` ${ORIGINS[entry.origin] ?? `(${entry.origin})`}` : ""
      return { text: `Schedules changed${where} (${items} ${items === 1 ? "item" : "items"})`, failed: false }
    }
    case "boot": return { text: `Pi started${typeof entry.version === "string" ? `, version ${entry.version}` : ""}`, failed: false }
    case "dropped": {
      const count = typeof entry.count === "number" ? entry.count : 0
      const reasons = entry.reasons && typeof entry.reasons === "object" ? Object.keys(entry.reasons).map((r) => CODES[r] ?? r.replace(/_/g, " ")).join(", ") : ""
      return { text: `${count} ${count === 1 ? "message" : "messages"} ignored${reasons ? `: ${reasons}` : ""}`, failed: false }
    }
    case "car_code": return { text: CAR_CODE[what] ? CAR_CODE[what].charAt(0).toUpperCase() + CAR_CODE[what].slice(1) : `Car code: ${what}`, failed: false }
    case "rotate": return { text: "Sentry Mate's key was replaced", failed: false }
    case "pair": return { text: `Pairing: ${WHAT.pair[what] ?? what}`, failed: false }
    case "kill": {
      const listed = Array.isArray(entry.ids) ? entry.ids.length : 0
      const total = listed + (typeof entry.more === "number" ? entry.more : 0)
      return { text: `Commands stopped: ${WHAT.kill[what] ?? what}${total ? ` (${total})` : ""}`, failed: false }
    }
    case "relock": {
      // A dropped one has its own red line.
      if (typeof entry.dropped === "string") return { text: "Auto-relock", failed: false }
      const result = outcome(entry.status, entry.code)
      const tries = typeof entry.attempts === "number" ? ` after ${entry.attempts} lock ${entry.attempts === 1 ? "try" : "tries"}` : ""
      return { text: `Auto-relock: ${result.text}${tries}`, failed: result.failed }
    }
    default: return null
  }
}

/** An entry's own fields, without the ones every entry has. A null (or an
 *  absent) field is never shown. */
export function fields(line: string): string {
  const entry = parse(line)
  if (!entry) return ""
  const kind = typeof entry.kind === "string" ? entry.kind : ""
  return Object.entries(entry)
    .filter(([key, value]) => !["n", "prev", "at_ms", "kind"].includes(key) && value !== null && value !== undefined)
    .filter(([key]) => !(kind === "relock" && key === "dropped"))
    .map(([key, value]) => {
      if (key === "what" && typeof value === "string") return WHAT[kind]?.[value] ?? value
      if (kind === "relock" && key === "attempts") return `${String(value)} lock ${value === 1 ? "try" : "tries"}`
      if (kind === "kill" && key === "more" && value === 0) return ""
      if (kind === "kill" && key === "more") return `and ${String(value)} more`
      return `${key} ${typeof value === "string" ? value : JSON.stringify(value)}`
    })
    .filter((text) => text !== "")
    .join(" · ")
}
