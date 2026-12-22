import { useCallback, useEffect, useState } from "react"
import { responseError } from "@/lib/file-upload"

export const CAR_HAS_DRIVE = "The car is using this drive. Disconnect it from the car first."

/**
 * Whether the car has the USB drives now. The Music, LightShow and Boombox
 * drives can be changed only while it does not (crates/api/src/media_drive.rs).
 */
export function useMediaDrive(watch: boolean) {
  const [connected, setConnected] = useState<boolean | null>(null)
  const [switching, setSwitching] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    const response = await fetch("/api/status").catch(() => null)
    const active = response?.ok ? (await response.json().catch(() => null))?.drives_active : undefined
    setConnected(active === "yes" ? true : active === "no" ? false : null)
  }, [])

  useEffect(() => {
    if (!watch) return
    const first = setTimeout(() => void refresh(), 0)
    const timer = setInterval(() => { if (!document.hidden) void refresh() }, 10_000)
    return () => { clearTimeout(first); clearInterval(timer) }
  }, [watch, refresh])

  const connect = useCallback(async (next: boolean) => {
    setSwitching(true)
    setError(null)
    try {
      const response = await fetch("/api/system/toggle-drives", {
        method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ connected: next }),
      })
      if (!response.ok) throw new Error(await responseError(response, `Could not ${next ? "connect" : "disconnect"} the USB drives`))
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not reach the Pi.")
    }
    await refresh()
    setSwitching(false)
  }, [refresh])

  return { connected, switching, error, connect }
}
