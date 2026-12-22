import { useEffect, useRef, useState } from "react"
import { pollRestart, probeRestart } from "./restartWatch"

const GIVE_UP_MS = 5 * 60_000

export const NOT_BACK = "The Pi hasn't come back. Check its power and Wi-Fi."

/** Restarts the Pi and follows it until it is back, or says that it is not. */
export function useRestart(onBack: () => void) {
  const [restarting, setRestarting] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const stop = useRef<(() => void) | null>(null)
  useEffect(() => () => stop.current?.(), [])

  async function restart() {
    stop.current?.()
    setError(null)
    setRestarting(true)
    try {
      const status = await fetch("/api/setup/status", { cache: "no-store" }).then((reply) => reply.json()).catch(() => null)
      const bootId: string | null = status?.boot_id || null
      const response = await fetch("/api/system/reboot", { method: "POST" })
      if (!response.ok) throw new Error()
      const stopPoll = pollRestart(() => probeRestart(bootId), (result) => {
        if (!result.back) return false
        stop.current?.()
        setRestarting(false)
        if (result.signedOut) window.location.reload()
        else onBack()
        return true
      }, 3000)
      const giveUp = setTimeout(() => {
        stopPoll()
        setRestarting(false)
        setError(NOT_BACK)
      }, GIVE_UP_MS)
      stop.current = () => { stopPoll(); clearTimeout(giveUp) }
    } catch {
      setRestarting(false)
      setError("Reboot failed")
    }
  }

  return { restarting, error, restart, clearError: () => setError(null) }
}
