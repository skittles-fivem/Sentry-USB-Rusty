import { formatRelativeTime } from "@/lib/drive-format"
import type { ArchiveState } from "@/lib/api"
import { settingsHref } from "@/lib/settings/areas"

export interface ArchiveStateLine {
  text: string
  tone: "ok" | "warn" | "error" | "muted"
  links?: { label: string; to: string }[]
}

const LOG = { label: "Open log", to: "/logs?tab=archiveloop" }
const TEST = { label: "Test connection", to: settingsHref({ area: "footage", row: "archive-test" }) }

/** Why it failed: the reasons archive_state_result in run/archiveloop writes. */
const WHY: Record<string, string> = {
  connect_failed: "the Pi could not open the share. Check the share name, user name and password.",
  prepare_failed: "the Pi could not get the clips ready",
  copy_failed: "the copy stopped with an error",
  full: "the archive server is full",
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
    case "failed": {
      const counts = left > 0 ? `${files(copied)} copied, ${left.toLocaleString()} left` : ""
      // An ordinary drive-off or a change of Wi-Fi is not a fault.
      if (last.reason === "link_lost" || last.reason === "link_switch") {
        const what = last.reason === "link_lost" ? "the server went out of reach" : "the Pi changed Wi-Fi"
        return { tone: "muted", text: `Last archive stopped ${when} when ${what}${counts && `: ${counts}`}. The rest follows next time.` }
      }
      // The line below already says so while it waits for space.
      const why = last.reason === "full" && state.wait === "full" ? undefined : WHY[last.reason ?? ""]
      const detail = why && counts ? `${why}. ${counts}` : why || counts
      return {
        tone: "error",
        text: `Last archive failed ${when}${detail && `: ${detail}`}`,
        links: last.reason === "connect_failed" ? [TEST, LOG] : [LOG],
      }
    }
    default: return null
  }
}

/** What the Pi waits for before the next archive, or null when nothing needs saying. */
function waitLine(state: ArchiveState, now: Date, wifi: string): ArchiveStateLine | null {
  const untilMs = state.until ? state.until * 1000 : null
  // A clock time, not a countdown: this line is only as new as the last poll.
  const at = untilMs !== null && untilMs > now.getTime()
    ? `at ${new Date(untilMs).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}` : "shortly"
  switch (state.wait) {
    // Away from home, or home with the server off: the Pi can't tell which.
    case "away": return {
      tone: "muted",
      text: "The archive server does not answer. Archiving starts by itself when it does."
        + (wifi ? ` The Pi is on Wi-Fi “${wifi}”. If that is home, check that the server is on.` : ""),
    }
    case "retry": return { tone: "warn", text: `Trying again ${at}.` }
    case "full": return { tone: "error", text: "The archive server is full. Free up space, then tap Archive now." }
    case "travel": return { tone: "muted", text: `Travel Mode: next archive ${at}.` }
    default: return null
  }
}

/** The lines the Dashboard shows while nothing is running. Empty: show nothing. `wifi`: the network the Pi is on. */
export function archiveStateLines(state: ArchiveState | null | undefined, now: Date = new Date(), wifi = ""): ArchiveStateLine[] {
  if (!state) return []
  const lines = [lastLine(state, now), waitLine(state, now, wifi)].filter((line): line is ArchiveStateLine => line !== null)
  if (lines.length === 0) return [{ tone: "muted", text: "No archive has run yet." }]
  return lines
}
