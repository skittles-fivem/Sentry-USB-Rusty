import { useState } from "react"
import { Callout, RowButton, RowError, SettingRow } from "@/components/settings/rows/SettingsRows"
import { RowInput } from "@/components/settings/rows/RowControls"
import { agoText } from "@/lib/schedules"
import { serviceAdvice, saveTimeServer, timeWarning, useTimeSync, type TimeAnswer, type TimeSync } from "@/lib/timeSync"

/** "Clock synced 5 min ago · 192.0.2.1, from your router"; a server that has not synced it is only "trying". */
function clockLine(sync: TimeSync): string {
  const ago = sync.synced && sync.last_sync_ms ? ` ${agoText(sync.last_sync_ms, Date.now())}` : ""
  const state = sync.synced ? `Clock synced${ago}` : "Clock not synced yet"
  if (!sync.setting_used) return `${state}. This Pi keeps its clock with ${sync.service}, which has its own settings.`
  if (!sync.server) return state
  const from = sync.source === "gateway" ? ", your router"
    : sync.source === "router" ? ", from your router"
    : sync.source === "file" ? `, set in ${sync.source_file?.split("/").pop() ?? "a file on the Pi"}` : ""
  const trying = sync.synced && !sync.server_synced ? "trying " : ""
  return `${state} · ${trying}${sync.server}${from}`
}

const SAVED: Record<TimeAnswer, string> = {
  answered: "Saved. This time server answers.",
  not_set: "Saved, but this time server has no time itself: its own clock is not set.",
  no_answer: "Saved, but this time server does not answer (UDP port 123 may be blocked by your router).",
  name_lookup: "Saved, but this name was not found.",
}

/** The result of a save: that the server answers is no use while nothing asks it. */
function savedNote(test: TimeAnswer, sync: TimeSync | null) {
  if (sync?.service === null) return <Callout tone="amber">Saved, but no time service is running on this Pi.</Callout>
  return <Callout tone={test === "answered" ? "green" : "amber"}>{SAVED[test]}</Callout>
}

function advice(sync: TimeSync | null): string {
  return serviceAdvice(sync) ?? (sync?.problem === "not_set"
    ? "Set the time on that device, or enter another time server."
    : "The Pi asked your router and several internet time servers. Allow outbound UDP port 123 in your router, or enter a time server that answers.")
}

/** The Pi's time server: empty is automatic. Saved on its own, not with the bar, as it applies at once. */
export function TimeServerRow() {
  const { sync, setSync } = useTimeSync()
  const [draft, setDraft] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [test, setTest] = useState<TimeAnswer | null>(null)
  const value = draft ?? sync?.setting ?? ""
  const changed = !!sync && value.trim() !== sync.setting
  const warning = timeWarning(sync)

  async function save() {
    if (!changed || busy) return
    setBusy(true)
    setError(null)
    try {
      const next = await saveTimeServer(value.trim())
      setSync(next)
      setTest(next.test ?? null)
      setDraft(null)
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not save the time server.")
    } finally {
      setBusy(false)
    }
  }

  const ownFile = sync?.setting && sync.setting_used && sync.file_server && sync.file_server !== sync.setting ? sync.file_server : null
  const below = (error || test || ownFile || warning) && (
    <div className="space-y-2">
      {error && <RowError>{error}</RowError>}
      {test && savedNote(test, sync)}
      {ownFile && <p className="t-xs">{ownFile}, set in a file on the Pi, stays in use too.</p>}
      {warning && (
        <Callout tone="amber" title={warning}>
          Car control refuses every command until the clock is synced. {advice(sync)}
        </Callout>
      )}
    </div>
  )
  return (
    <SettingRow id="time-server" label="Time server" hint={sync ? clockLine(sync) : undefined} below={below}>
      <RowInput aria-label="Time server" placeholder="Automatic" maxLength={253} autoCapitalize="none" spellCheck={false}
        bad={!!error} value={value} disabled={!sync || busy || !sync.setting_used}
        onChange={(event) => { setDraft(event.target.value); setError(null); setTest(null) }}
        onKeyDown={(event) => { if (event.key === "Enter") void save() }} />
      {changed && <RowButton kind="primary" disabled={busy} onClick={() => { void save() }}>{busy ? "Saving…" : "Save"}</RowButton>}
    </SettingRow>
  )
}
