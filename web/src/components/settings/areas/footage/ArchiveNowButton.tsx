import { useEffect, useRef, useState } from "react"
import { CachedIcon, ProgressActivityIcon } from "@/components/icons"
import { RowButton, RowError } from "@/components/settings/rows/SettingsRows"
import { useArchiving } from "@/hooks/useArchiving"

/**
 * Starts an archive run now, and says what the Pi answered. `running` is for a
 * page that already knows whether one runs; without it the button asks itself.
 */
export function ArchiveNowButton({ running }: { running?: boolean } = {}) {
  const [loading, setLoading] = useState(false)
  const [reply, setReply] = useState<{ text: string; failed: boolean } | null>(null)
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null)
  // An archive that is already running cannot be started again.
  const own = useArchiving(running === undefined)
  const archiving = running ?? own.archiving
  useEffect(() => () => { if (timer.current) clearTimeout(timer.current) }, [])

  async function run() {
    if (timer.current) clearTimeout(timer.current)
    setLoading(true)
    setReply(null)
    try {
      const response = await fetch("/api/system/trigger-sync", { method: "POST" })
      const data = await response.json().catch(() => null)
      if (!response.ok) throw new Error(data?.error)
      setReply({ text: data?.message ?? "Archiving requested.", failed: false })
    } catch (e) {
      setReply({ text: (e instanceof Error && e.message) || "Could not start an archive. Try again.", failed: true })
    }
    setLoading(false)
    timer.current = setTimeout(() => setReply(null), 10000)
  }

  const busy = loading || archiving
  const Icon = busy ? ProgressActivityIcon : CachedIcon
  return (
    <>
      <RowButton kind="primary" disabled={busy} onClick={() => void run()}>
        <Icon className={busy ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
        {archiving ? "Archiving" : "Archive now"}
      </RowButton>
      {reply && (reply.failed
        ? <RowError>{reply.text}</RowError>
        : <p className="t-xs text-[11.5px]" role="status">{reply.text}</p>)}
    </>
  )
}
