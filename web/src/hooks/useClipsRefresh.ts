import { useCallback, useEffect, useRef, useState } from "react"

/** GET /api/clips/freshness, POST /api/clips/refresh (the app's contract). */
export interface Freshness {
  snapshot_ts: number | null
  refreshing: boolean
  next_refresh_ts: number | null
  checked_ts: number | null
  server_ts: number
}

export function formatAgo(secs: number): string {
  if (secs < 60) return `${Math.max(0, Math.round(secs))} s`
  if (secs < 3600) return `${Math.round(secs / 60)} min`
  const h = Math.floor(secs / 3600)
  const m = Math.round((secs % 3600) / 60)
  return m ? `${h} h ${m} min` : `${h} h`
}

/**
 * How new the newest snapshot is, and a request for one now. Used by the
 * Snapshots page and the Viewer, so both say the same while waiting and when
 * the Pi says no. It asks only when `load` is called; a snapshot is taken only
 * by `request`. `onTaken` runs when one that was seen running has ended.
 */
export function useClipsRefresh(onTaken: () => void) {
  const [fresh, setFresh] = useState<Freshness | null>(null)
  // When that was read, by this browser's clock.
  const [readAt, setReadAt] = useState(0)
  const [note, setNote] = useState<string | null>(null)
  const wasRefreshing = useRef(false)
  // The newest snapshot and last check when a snapshot was asked for here.
  const asked = useRef<{ snapshot: number | null; checked: number | null } | null>(null)
  const taken = useRef(onTaken)
  useEffect(() => { taken.current = onTaken })

  const load = useCallback(async () => {
    try {
      const response = await fetch("/api/clips/freshness")
      if (!response.ok) return
      const next: Freshness = await response.json()
      if (typeof next?.server_ts !== "number") return
      setFresh(next)
      setReadAt(Date.now())
      // A snapshot started here (or by the app) just finished.
      if (wasRefreshing.current && !next.refreshing) taken.current()
      wasRefreshing.current = next.refreshing
      if (asked.current && !next.refreshing) {
        const { snapshot, checked } = asked.current
        asked.current = null
        if (next.snapshot_ts === snapshot)
          setNote(next.checked_ts !== checked
            ? "No new footage since the last snapshot, so there is no new one."
            : "No snapshot was taken. An archive may have started, or the car's drive was busy. Try again later.")
      }
    } catch {
      // Offline for a moment: keep the last values.
    }
  }, [])

  async function request() {
    setNote(null)
    const before = { snapshot: fresh?.snapshot_ts ?? null, checked: fresh?.checked_ts ?? null }
    try {
      const response = await fetch("/api/clips/refresh", { method: "POST" })
      const next: Freshness = await response.json()
      if (typeof next?.server_ts !== "number") throw new Error()
      setFresh(next)
      setReadAt(Date.now())
      wasRefreshing.current = next.refreshing
      asked.current = next.refreshing ? before : null
      if (!next.refreshing)
        setNote(next.next_refresh_ts && next.next_refresh_ts > next.server_ts
          ? `Snapshots can be asked for only every few minutes. Try again in ${formatAgo(next.next_refresh_ts - next.server_ts)}.`
          : "Can't take a snapshot right now (an archive is running, a snapshot is already in progress, or space is low).")
    } catch {
      setNote("Couldn't reach the Pi. Try again.")
    }
  }

  return { fresh, readAt, note, load, request }
}
