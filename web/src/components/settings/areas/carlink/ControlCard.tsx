import { useState } from "react"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { RowError, RowSwitch, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { GROUPS, carlink, parseView, type GroupName, type View } from "./api"

const OPENING = ["0", "1", "2", "3"] as const

/**
 * The Pi's own switches (I.7): the master switch, the E.4 groups and the
 * opening cap. All start off; the groups only count while the master is on.
 * A group can always be turned off; turning one on waits for the master.
 */
export function ControlCard({ view, onView }: { view: View; onView: (view: View) => void }) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  async function save(body: { master_on?: boolean; groups?: Partial<Record<GroupName, boolean>>; opening_per_h?: number }) {
    setBusy(true)
    setError(null)
    try {
      onView(await carlink("PUT", "/settings", parseView, body))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  const master = view.control_on
  return (
    <SettingsGroup title="Control">
      <SettingRow id="carlink-master" label="Accept commands from Sentry Mate"
        hint="Off stops any command at once. No code is needed to turn it off."
        below={error && <RowError>{error}</RowError>}>
        <RowSwitch label="Accept commands from Sentry Mate" checked={master} disabled={busy}
          onChange={(next) => { void save({ master_on: next }) }} />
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
      <SettingRow id="carlink-opening" label="Opening commands per hour"
        hint="Unlock, frunk, trunk, doors, tonneau, windows vent, sunroof, HomeLink and remote start. It can be lowered, never raised above 3.">
        <RowSegmented label="Opening commands per hour" value={String(view.opening_per_h)} disabled={busy}
          options={OPENING.map((value) => ({ value, label: value }))}
          onChange={(next) => { void save({ opening_per_h: Number(next) }) }} />
      </SettingRow>
      <SettingRow id="carlink-groups" hint="The allow list is a policy, not a lock: the Pi's key in the car is a full key."
        label="About the allow list" />
    </SettingsGroup>
  )
}
