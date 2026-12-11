import { useCallback, useEffect, useState } from "react"
import { diskHealthOf, type DiskHealth } from "@/components/storage/diskHealth"

/** The footage-drive health monitor (GET /api/storage/health → `monitor`). */
export interface StorageMonitor {
  state: "ok" | "warning" | "failed"
  since_unix: number | null
  device: string | null
  reason: string | null
  first_line: string | null
  last_line: string | null
  events: number
}

/**
 * Polls the footage-drive monitor once a minute for the dashboard banner,
 * and the drives' health percentage for the Storage tile.
 * Older servers have no `monitor` field: the hook then reports nothing.
 */
export function useStorageHealth(): { monitor: StorageMonitor | null; disk: DiskHealth | null; dismiss: () => void } {
  const [monitor, setMonitor] = useState<StorageMonitor | null>(null)
  const [disk, setDisk] = useState<DiskHealth | null>(null)

  const refresh = useCallback(() => {
    fetch("/api/storage/health")
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        setMonitor((d?.monitor as StorageMonitor | undefined) ?? null)
        setDisk(diskHealthOf(d))
      })
      .catch(() => {})
  }, [])

  useEffect(() => {
    refresh()
    const id = window.setInterval(refresh, 60_000)
    return () => window.clearInterval(id)
  }, [refresh])

  const dismiss = useCallback(() => {
    fetch("/api/storage/health/dismiss", { method: "POST" })
      .then(() => refresh())
      .catch(() => {})
  }, [refresh])

  return { monitor, disk, dismiss }
}
