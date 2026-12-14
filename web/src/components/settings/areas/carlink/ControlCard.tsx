import { useState } from "react"
import { RowInput } from "@/components/settings/rows/RowControls"
import { Callout, RowButton, RowError, RowSwitch, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { useAppDialog } from "@/components/ui/useAppDialog"
import { GROUPS, RELOCK_MAX_S, RELOCK_MIN_S, carlink, parseView, piTime, vinOffText, type GroupName, type Limits, type View } from "./api"
import { LimitRows } from "./LimitRows"

/**
 * The Pi's own switches (I.7): the master switch and the E.4 groups, all off
 * at the start (the groups only count while the master is on), and the
 * owner's limits (I.4), none at the start.
 * A group can always be turned off; turning one on waits for the master.
 */
export function ControlCard({ view, onView }: { view: View; onView: (view: View) => void }) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // A limit's error is shown with the limits.
  const [limitError, setLimitError] = useState<string | null>(null)
  const { confirm, dialog } = useAppDialog()

  // The text being typed; null shows the saved value.
  const [draft, setDraft] = useState<string | null>(null)
  const relock = draft ?? String(view.relock_s)
  const relockN = Number(relock)
  const relockOk = /^\d+$/.test(relock) && relockN >= RELOCK_MIN_S && relockN <= RELOCK_MAX_S

  async function save(body: {
    master_on?: boolean; groups?: Partial<Record<GroupName, boolean>>; relock_s?: number; limits?: Partial<Limits>
  }) {
    const show = body.limits ? setLimitError : setError
    setBusy(true)
    show(null)
    try {
      onView(await carlink("PUT", "/settings", parseView, body))
    } catch (err) {
      show(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  async function releaseHold() {
    setBusy(true)
    setError(null)
    try {
      onView(await carlink("POST", "/sentry-hold/release", parseView, { confirm: true }))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  // I.1: a BLE key for another car keeps control off whatever the switch says.
  const vinMismatch = view.paired ? vinOffText(view.paired) : null
  const master = view.control_on

  /** Master off drops every running auto-relock (I.6): say so first. */
  async function setMaster(next: boolean) {
    if (!next && view.relock_watches > 0) {
      const ok = await confirm({
        title: "Turn car control off",
        message: "An auto-relock is running. Turning control off drops it, and the car may stay unlocked.",
        confirmLabel: "Turn off",
        danger: true,
      })
      if (!ok) return
    }
    await save({ master_on: next })
  }
  const holdSince = view.sentry_hold ? piTime(view.sentry_hold.since_ms) : null
  return (<>
    <SettingsGroup title="Control">
      {dialog}
      <SettingRow id="carlink-master" label="Accept commands from Sentry Mate"
        hint="Off stops any command at once and drops a running auto-relock. No code is needed to turn it off."
        below={<>
          {vinMismatch && <Callout tone="red" title="Control is off">{vinMismatch}</Callout>}
          {error && <RowError>{error}</RowError>}
        </>}>
        <RowSwitch label="Accept commands from Sentry Mate" checked={master} disabled={busy}
          onChange={(next) => { void setMaster(next) }} />
      </SettingRow>
      {view.groups.map((group) => {
        const meta = GROUPS[group.name]
        return (
          <SettingRow key={group.name} id="carlink-groups" label={meta.label} hint={meta.hint}>
            <RowSwitch label={meta.label} checked={group.on} disabled={busy || (!master && !group.on)}
              onChange={(next) => { void save({ groups: { [group.name]: next } }) }} />
          </SettingRow>
        )
      })}
      <SettingRow id="carlink-relock" label="Lock again after unlock if no door opens within"
        hint={`${RELOCK_MIN_S} to ${RELOCK_MAX_S} seconds. After an unlock from Sentry Mate, the Pi locks the car again unless a door, the trunk or the frunk opens, someone is in the car, or it leaves Park.`}>
        <RowInput small aria-label="Relock seconds" inputMode="numeric" suffix="s" value={relock} bad={!relockOk}
          disabled={busy} onChange={(e) => setDraft(e.target.value)}
          onBlur={() => {
            if (!relockOk) return
            setDraft(null)
            if (relockN !== view.relock_s) void save({ relock_s: relockN })
          }} />
      </SettingRow>
      <SettingRow id="carlink-sentry-hold" label="Sentry hold"
        hint={view.sentry_hold
          ? `Sentry Mate turned Sentry Mode off${holdSince ? ` (${holdSince})` : ""}. Keep-awake leaves it off until Sentry Mate turns it on, the car leaves Park, or you release the hold. After a release, Sentry Mode comes back on at the next keep-awake start, not during one already running.`
          : "None. A Sentry Mode off from Sentry Mate keeps keep-awake from turning it back on."}>
        {view.sentry_hold && (
          <RowButton disabled={busy} onClick={() => { void releaseHold() }}>Release the Sentry hold</RowButton>
        )}
      </SettingRow>
      <SettingRow id="carlink-groups" hint="The allow list is a policy, not a lock: the Pi's key in the car is a full key."
        label="About the allow list" />
    </SettingsGroup>
    <LimitRows limits={view.limits} busy={busy} error={limitError} onSave={(limits) => { void save({ limits }) }} />
  </>)
}
