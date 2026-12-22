import { formatRelativeTime } from "@/lib/drive-format"
import type { ArchiveState } from "@/lib/api"

export interface ArchiveStateLine {
  text: string
  tone: "ok" | "warn" | "error" | "muted"
}

const files = (n: number) => `${n.toLocaleString()} ${n === 1 ? "file" : "files"}`

/** How the last archive went, or null before the first one. */
function lastLine(state: ArchiveState, now: Date): ArchiveStateLine | null {
  const last = state.last
  if (!last || !Number.isFinite(last.finished_unix)) return null
  const at = formatRelativeTime(new Date(last.finished_unix * 1000).toISOString(), now)
  const when = at.replace(/^(Today|Yesterday)/, (day) => day.toLowerCase())
  const copied = Number(last.files_archived) || 0
  const left = Number(last.files_left) || 0
  switch (last.result) {
    case "ok": return { tone: "ok", text: `Last archive: ${when}, ${files(copied)} copied` }
    case "nothing_new": return { tone: "ok", text: `Last archive: ${when}, nothing new to copy` }
    case "cancelled": return { tone: "muted", text: `Last archive: cancelled ${when}` }
    case "failed": return {
      tone: "error",
      text: `Last archive failed ${when}${left > 0 ? `: ${files(copied)} copied, ${left.toLocaleString()} left` : ""}`,
    }
    default: return null
  }
}

/** What the Pi waits for before the next archive, or null when nothing needs saying. */
function waitLine(state: ArchiveState, now: Date): ArchiveStateLine | null {
  const untilMs = state.until ? state.until * 1000 : null
  // A clock time, not a countdown: this line is only as new as the last poll.
  const at = untilMs !== null && untilMs > now.getTime()
    ? `at ${new Date(untilMs).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}` : "shortly"
  switch (state.wait) {
    case "away": return { tone: "muted", text: "Waiting for the archive server. It starts by itself once the Pi is home." }
    case "retry": return { tone: "warn", text: `Trying again ${at}.` }
    case "full": return { tone: "error", text: "The archive server is full. Free up space, then tap Archive now." }
    case "travel": return { tone: "muted", text: `Travel Mode: next archive ${at}.` }
    default: return null
  }
}

/** The lines the Dashboard shows while nothing is running. Empty: show nothing. */
export function archiveStateLines(state: ArchiveState | null | undefined, now: Date = new Date()): ArchiveStateLine[] {
  if (!state) return []
  const lines = [lastLine(state, now), waitLine(state, now)].filter((line): line is ArchiveStateLine => line !== null)
  if (lines.length === 0) return [{ tone: "muted", text: "No archive has run yet." }]
  return lines
}
