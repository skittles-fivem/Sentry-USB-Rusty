import { useState } from "react"
import { RowInput } from "@/components/settings/rows/RowControls"
import { Callout, RowButton, RowError, RowSwitch, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { useAppDialog } from "@/components/ui/useAppDialog"
import { GROUPS, RELOCK_MAX_S, RELOCK_MIN_S, carlink, parseView, piTime, vinOffText, type GroupName, type Limits, type View } from "./api"
import { LimitRows } from "./LimitRows"
import type { Change } from "./useChanges"
import { usePressEnd } from "./usePressEnd"

/**
 * The Pi's own switches (I.7): the master switch and the E.4 groups, all off
 * at the start (the groups only count while the master is on), and the
 * owner's limits (I.4), none at the start.
 * A group can always be turned off; turning one on waits for the master.
 * Leaving a number box saves it, often because a switch is being pressed, so
 * a save disables nothing here, and an error line comes or goes only after the
 * press: the browser would drop that click.
 */
export function ControlCard({ view, onChange }: { view: View; onChange: Change }) {
  const [releasing, setReleasing] = useState(false)
  // Master switch changes the Pi has not answered yet.
  const [masterSaves, setMasterSaves] = useState(0)
  const [error, setError] = useState<string | null>(null)
  // The errors of a number are shown with it, below the switches.
  const [relockError, setRelockError] = useState<string | null>(null)
  const [limitError, setLimitError] = useState<string | null>(null)
  const { confirm, dialog } = useAppDialog()
  const pressEnd = usePressEnd()

  // The text being typed; null shows the saved value.
  const [draft, setDraft] = useState<string | null>(null)
  const relock = draft ?? String(view.relock_s)
  const relockN = Number(relock)
  const relockOk = /^\d+$/.test(relock) && relockN >= RELOCK_MIN_S && relockN <= RELOCK_MAX_S

  async function save(body: {
    master_on?: boolean; groups?: Partial<Record<GroupName, boolean>>; relock_s?: number; limits?: Partial<Limits>
  }) {
    const setText = body.limits ? setLimitError : body.relock_s !== undefined ? setRelockError : setError
    const show = (text: string | null) => pressEnd().then(() => setText(text))
    void show(null)
    const groups = Object.values(body.groups ?? {})
    const kind = body.master_on === false ? "off" : body.master_on || groups.includes(true) ? "on" : "settings"
    // The Pi takes an "off" whatever the page last saw, and an older Pi knows no revision.
    const onlyOff = kind === "off" || groups.includes(false)
    try {
      await onChange((rev) => carlink("PUT", "/settings", parseView, onlyOff || rev === null ? body : { ...body, settings_rev: rev }), (now) => ({
        ...now,
        control_on: body.master_on ?? now.control_on,
        groups: now.groups.map((group) => ({ ...group, on: body.groups?.[group.name] ?? group.on })),
        relock_s: body.relock_s ?? now.relock_s,
        limits: { ...now.limits, ...body.limits },
      }), kind)
    } catch (err) {
      await show(err instanceof Error ? err.message : String(err))
    }
  }

  async function releaseHold() {
    setReleasing(true)
    setError(null)
    try {
      await onChange(() => carlink("POST", "/sentry-hold/release", parseView, { confirm: true }))
    } catch (err) {
      await pressEnd()
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setReleasing(false)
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
    setMasterSaves((n) => n + 1)
    await save({ master_on: next })
    setMasterSaves((n) => n - 1)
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
        <RowSwitch label="Accept commands from Sentry Mate" checked={master}
          onChange={(next) => { void setMaster(next) }} />
        {/* Out of the flow, so that it moves no switch. */}
        {masterSaves > 0 && (
          <span role="status" className="pointer-events-none absolute bottom-0.5 right-3.5 text-[10px] text-slate-400">Saving...</span>
        )}
      </SettingRow>
      {view.groups.map((group) => {
        const meta = GROUPS[group.name]
        return (
          <SettingRow key={group.name} id="carlink-groups" label={meta.label} hint={meta.hint}>
            <RowSwitch label={meta.label} checked={group.on} disabled={!master && !group.on}
              onChange={(next) => { void save({ groups: { [group.name]: next } }) }} />
          </SettingRow>
        )
      })}
      <SettingRow id="carlink-relock" label="Lock again after unlock if no door opens within"
        hint={`${RELOCK_MIN_S} to ${RELOCK_MAX_S} seconds. After an unlock from Sentry Mate, the Pi locks the car again unless a door, the trunk or the frunk opens, someone is in the car, or it leaves Park.`}
        below={relockError && <RowError>{relockError}</RowError>}>
        <RowInput small aria-label="Relock seconds" inputMode="numeric" suffix="s" value={relock} bad={!relockOk}
          onChange={(e) => setDraft(e.target.value)}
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
          <RowButton disabled={releasing} onClick={() => { void releaseHold() }}>Release the Sentry hold</RowButton>
        )}
      </SettingRow>
      <SettingRow id="carlink-groups" hint="The allow list is a policy, not a lock: the Pi's key in the car is a full key."
        label="About the allow list" />
    </SettingsGroup>
    <LimitRows limits={view.limits} error={limitError} onSave={(limits) => { void save({ limits }) }} />
  </>)
}
