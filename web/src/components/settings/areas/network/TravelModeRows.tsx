import { useEffect, useRef, useState } from "react"
import { Callout, RowError, RowSwitch, SettingRow } from "@/components/settings/rows/SettingsRows"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { api } from "@/lib/api"

/** Compact snapshot cadence. */
function fmtInterval(sec: number): string {
  if (sec < 90) return `${Math.round(sec)} sec`
  return `${Math.round(sec / 60)} min`
}

interface Props {
  /** A link asked for Travel Mode (`?travel=1`): bring its row into view. */
  requested?: boolean
  /** The request was handled. */
  onRequestHandled?: () => void
}

/**
 * Travel Mode's three switches, as the old Travel Mode dialog had them.
 * They are locked while an archive runs, so keep-awake stays in step.
 */
export function TravelModeRows({ requested = false, onRequestHandled }: Props) {
  const [enabled, setEnabled] = useState(false)
  const [halfSnapshots, setHalfSnapshots] = useState(false)
  const [fastRetry, setFastRetry] = useState(false)
  // Matches the archive-loop default until status loads.
  const [intervalSec, setIntervalSec] = useState(3480)
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  /** The row whose change was not saved. */
  const [failed, setFailed] = useState<"travel" | "snapshots" | "retry" | null>(null)
  const [archiving, setArchiving] = useState(false)
  const anchor = useRef<HTMLSpanElement>(null)

  useEffect(() => {
    let cancelled = false
    api.getTravelMode()
      .then((r) => {
        if (cancelled) return
        setEnabled(r.enabled === true)
        setHalfSnapshots(r.half_snapshots === true)
        setFastRetry(r.fast_retry === true)
        if (typeof r.snapshot_interval_sec === "number") setIntervalSec(r.snapshot_interval_sec)
      })
      .catch(() => {})
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [])

  // Do not change travel flags mid-archive; that would desynchronize keep-awake.
  useEffect(() => {
    let cancelled = false
    const check = () => api.getDriveStatus()
      .then((s) => { if (!cancelled) setArchiving(Boolean(s.archiving)) })
      .catch(() => {})
    void check()
    const id = setInterval(check, 4000)
    return () => {
      cancelled = true
      clearInterval(id)
    }
  }, [])

  useEffect(() => {
    if (!requested) return
    const target = anchor.current
    target?.scrollIntoView?.({ block: "center" })
    target?.querySelector("input")?.focus({ preventScroll: true })
    onRequestHandled?.()
  }, [requested, onRequestHandled])

  const locked = loading || saving || archiving

  async function toggle(next: boolean) {
    if (archiving) return
    setSaving(true)
    setFailed(null)
    setEnabled(next)
    try {
      const r = await api.setTravelMode(next)
      setEnabled(typeof r.enabled === "boolean" ? r.enabled : next)
    } catch {
      setEnabled(!next)
      setFailed("travel")
    } finally {
      setSaving(false)
    }
  }

  async function toggleHalf(next: boolean) {
    if (archiving) return
    setSaving(true)
    setFailed(null)
    setHalfSnapshots(next)
    try {
      const r = await api.setTravelMode(enabled, next)
      setHalfSnapshots(typeof r.half_snapshots === "boolean" ? r.half_snapshots : next)
      if (typeof r.snapshot_interval_sec === "number") setIntervalSec(r.snapshot_interval_sec)
    } catch {
      setHalfSnapshots(!next)
      setFailed("snapshots")
    } finally {
      setSaving(false)
    }
  }

  async function toggleFastRetry(next: boolean) {
    if (archiving) return
    setSaving(true)
    setFailed(null)
    setFastRetry(next)
    try {
      const r = await api.setTravelMode(enabled, undefined, next)
      setFastRetry(typeof r.fast_retry === "boolean" ? r.fast_retry : next)
    } catch {
      setFastRetry(!next)
      setFailed("retry")
    } finally {
      setSaving(false)
    }
  }

  const notSaved = <RowError>Couldn’t save. Try again.</RowError>

  return (
    <>
      <SettingRow id="travel-mode" label="Travel Mode"
        below={archiving ? <Callout tone="amber">An archive is in progress — wait for it to finish to change Travel Mode.</Callout>
          : failed === "travel" && notSaved}>
        <span ref={anchor} className="inline-flex">
          <RowSwitch label="Travel Mode" checked={enabled} disabled={locked} onChange={(next) => void toggle(next)} />
        </span>
      </SettingRow>
      <SettingRow id="travel-snapshots" label="How often to take snapshots" below={failed === "snapshots" && notSaved}>
        <RowSegmented<"default" | "half"> label="How often to take snapshots"
          options={[
            { value: "default", label: `Every ${fmtInterval(intervalSec)}` },
            { value: "half", label: `Every ${fmtInterval(intervalSec / 2)}` },
          ]}
          value={halfSnapshots ? "half" : "default"}
          disabled={locked}
          onChange={(next) => { if ((next === "half") !== halfSnapshots) void toggleHalf(next === "half") }} />
      </SettingRow>
      <SettingRow id="travel-fast-retry" label="Retry quickly after failures"
        hint={!loading && !enabled ? "Only in Travel Mode" : undefined} below={failed === "retry" && notSaved}>
        <RowSwitch label="Retry quickly after failures" checked={fastRetry} disabled={locked || !enabled} onChange={(next) => void toggleFastRetry(next)} />
      </SettingRow>
    </>
  )
}
