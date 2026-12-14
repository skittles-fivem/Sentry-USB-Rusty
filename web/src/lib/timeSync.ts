// The Pi's clock sync and the Time server setting (/api/system/time-sync).
import { useCallback, useEffect, useState } from "react"

/** Whether a time server answered: `not_set` answers without having the time itself, `no_answer` is silence, `name_lookup` a name without an address. */
export type TimeAnswer = "answered" | "not_set" | "no_answer" | "name_lookup"

export interface TimeSync {
  synced: boolean
  service: string | null
  /** The Time server setting; empty is automatic. */
  setting: string
  /** False when another time service than systemd-timesyncd runs, which has its own settings. */
  setting_used: boolean
  /** The file that other service takes its servers from. */
  service_file: string | null
  server: string | null
  source: "setting" | "file" | "gateway" | "router" | "default" | null
  source_file: string | null
  file_server: string | null
  /** False with a synced clock: `server` is only being tried, it has not synced it lately. */
  server_synced: boolean
  last_sync_ms: number | null
  reachable: boolean | null
  /** Why no time server answers; `no_service`: no time service runs, so nothing sets the clock. */
  problem: TimeAnswer | "no_service" | null
  show_warning: boolean
  /** Only after a save: whether the new server answers. */
  test?: TimeAnswer | null
}

const URL = "/api/system/time-sync"
const REFRESH_MS = 30_000

function asTimeSync(value: unknown): TimeSync | null {
  const v = value as TimeSync | null
  return v && typeof v === "object" && typeof v.synced === "boolean" && typeof v.setting === "string" ? v : null
}

export async function readTimeSync(): Promise<TimeSync | null> {
  const res = await fetch(URL)
  return res.ok ? asTimeSync(await res.json()) : null
}

/** Saves the time server; empty is automatic. Throws with the Pi's own words when refused. */
export async function saveTimeServer(server: string): Promise<TimeSync> {
  const res = await fetch(URL, {
    method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ server }),
  })
  const body: unknown = await res.json().catch(() => null)
  const saved = res.ok ? asTimeSync(body) : null
  if (saved) return saved
  const error = (body as { error?: unknown } | null)?.error
  throw new Error(typeof error === "string" ? error : "Could not save the time server.")
}

/** The clock's state, read again every half minute while it is shown. */
export function useTimeSync(): { sync: TimeSync | null; setSync: (next: TimeSync) => void } {
  const [sync, setState] = useState<TimeSync | null>(null)
  const setSync = useCallback((next: TimeSync) => setState(next), [])
  useEffect(() => {
    let stopped = false
    const read = () => readTimeSync().then((next) => { if (!stopped && next) setState(next) }).catch(() => {})
    void read()
    const timer = setInterval(read, REFRESH_MS)
    return () => {
      stopped = true
      clearInterval(timer)
    }
  }, [])
  return { sync, setSync }
}

/** Why the clock cannot be set, when that is what the Pi found. */
export function timeWarning(sync: TimeSync | null): string | null {
  if (!sync?.show_warning) return null
  if (sync.problem === "no_service") return "No time service is running on this Pi"
  if (sync.problem === "name_lookup") return "Time server name not found (check the name, or the DNS server of your network)"
  if (sync.problem === "not_set") return "Time server has no time itself (it answers, but its own clock is not set)"
  return "Time server not reachable (UDP port 123 may be blocked by your router)"
}

/** What to do about the warning when the Time server setting is no help: no time service runs, or another one with its own settings. */
export function serviceAdvice(sync: TimeSync | null): string | null {
  if (sync?.problem === "no_service") return "Restart the Pi. If that does not help, turn systemd-timesyncd on again on the Pi."
  if (!sync || sync.setting_used !== false) return null
  const file = sync.service_file ?? "its configuration file"
  return sync.problem === "no_answer"
    ? `Allow outbound UDP port 123 in your router, or set a time server that answers in ${file} on the Pi.`
    : `Set a time server that answers in ${file} on the Pi.`
}
