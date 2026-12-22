import { useEffect, useRef, useState } from "react"
import { RowButton, RowError } from "@/components/settings/rows/SettingsRows"
import { responseError } from "@/lib/file-upload"

const LABELS = { idle: "Test the phone app", sending: "Sending…", sent: "Test sent" }

/** Sends a test notification to the paired phones only, not to the other services. */
export function SendTestButton() {
  const [state, setState] = useState<keyof typeof LABELS>("idle")
  const [error, setError] = useState<string | null>(null)
  const reset = useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(() => () => { if (reset.current) clearTimeout(reset.current) }, [])

  async function send() {
    if (reset.current) clearTimeout(reset.current)
    setState("sending")
    setError(null)
    const response = await fetch("/api/notifications/test", { method: "POST" }).catch(() => null)
    if (!response?.ok) {
      setState("idle")
      setError(response ? await responseError(response, "The test was not sent") : "Could not reach the Pi.")
      return
    }
    setState("sent")
    reset.current = setTimeout(() => setState("idle"), 3000)
  }

  return (
    <div className="flex flex-col items-end gap-1">
      <RowButton disabled={state === "sending"} onClick={() => void send()} className={state === "sent" ? "text-emerald-400" : undefined}>
        <span aria-live="polite">{LABELS[state]}</span>
      </RowButton>
      {error && <RowError>{error}</RowError>}
    </div>
  )
}
