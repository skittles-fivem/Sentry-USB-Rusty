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
