import { useState } from "react"
import { startSetupRun } from "@/lib/setup/apply"
import type { DestructiveChange } from "@/lib/setup/destructive"

const BUTTON = "rounded-lg border border-white/10 px-4 py-2 text-sm font-medium text-slate-300 transition-colors hover:bg-white/[0.06] disabled:opacity-50"

/**
 * Starts the setup run that failed again. The Pi refuses one that would erase
 * a drive until that is confirmed here, also when it was before the failure.
 */
export function RetrySetup({ onStarted }: { onStarted: () => void }) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [erases, setErases] = useState<DestructiveChange[] | null>(null)

  async function start(confirmed: DestructiveChange[] = []) {
    setBusy(true)
    setError(null)
    const outcome = await startSetupRun(confirmed.flatMap((change) => change.id ?? []))
    setBusy(false)
    setErases(outcome.status === "confirm" ? outcome.changes : null)
    if (outcome.status === "started") onStarted()
    else if (outcome.status === "error") setError(outcome.message)
  }

  if (erases) {
    return (
      <div role="alert" className="w-full rounded-lg border border-amber-500/20 bg-amber-500/5 p-4 text-left">
        <p className="text-sm font-medium text-slate-200">Setup will erase this data:</p>
        <ul className="mt-2 space-y-2">
          {erases.map((change) => (
            <li key={change.id ?? change.key} className="text-xs text-slate-400">
              <span className="font-medium text-slate-200">{change.label}</span>: {change.reason}
            </li>
          ))}
        </ul>
        <div className="mt-3 flex flex-wrap justify-end gap-2">
          <button type="button" className={BUTTON} disabled={busy} onClick={() => setErases(null)}>Cancel</button>
          <button type="button" disabled={busy} onClick={() => { void start(erases) }}
            className="rounded-lg bg-red-500 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-red-600 disabled:opacity-50">
            Delete data &amp; retry
          </button>
        </div>
      </div>
    )
  }
  return (
    <>
      <button type="button" className={BUTTON} disabled={busy} onClick={() => { void start() }}>Retry setup</button>
      {error && <p role="alert" className="w-full text-xs text-red-300">{error}</p>}
    </>
  )
}
