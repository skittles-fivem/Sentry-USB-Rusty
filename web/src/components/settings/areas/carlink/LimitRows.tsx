import { useState } from "react"
import { RowInput, RowSegmented } from "@/components/settings/rows/RowControls"
import { RowError, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { LIMITS, limitNumber, type LimitName, type Limits } from "./api"

const ROWS: { name: LimitName; id: string; label: string; hint: string }[] = [
  {
    name: "opening_per_h", id: "carlink-opening", label: "Opening commands per hour",
    hint: "Unlock, frunk, trunk, doors, tonneau, windows vent, sunroof, HomeLink and remote start. 0 blocks them all.",
  },
  {
    name: "risky_per_h", id: "carlink-risky", label: "Risky commands per hour",
    hint: "The opening commands, and others such as Sentry Mode off, PINs and removing keys. 0 blocks them all.",
  },
  {
    name: "all_per_min", id: "carlink-all", label: "All commands per minute",
    hint: "Every command, such as wake, honk and climate, the ones above too.",
  },
]

/** The owner's limits on Sentry Mate's commands (I.4): none until one is set here. */
export function LimitRows({ limits, busy, error, onSave }: {
  limits: Limits; busy: boolean; error: string | null; onSave: (change: Partial<Limits>) => void
}) {
  return (
    <SettingsGroup title="Limits">
      {ROWS.map((row) => (
        <LimitRow key={row.name} {...row} value={limits[row.name]} busy={busy} onSave={(value) => onSave({ [row.name]: value })} />
      ))}
      <SettingRow id="carlink-opening" label="About the limits"
        hint="Lock, the stop commands, cancel and Sentry Mate's own connection checks always go through and are not counted."
        below={error && <RowError>{error}</RowError>} />
    </SettingsGroup>
  )
}

function LimitRow({ name, id, label, hint, value, busy, onSave }: {
  name: LimitName; id: string; label: string; hint: string; value: number | null; busy: boolean
  onSave: (value: number | null) => void
}) {
  // The text being typed; null shows the saved value. "Limit" opens an empty
  // box: nothing is saved until a number is typed.
  const [draft, setDraft] = useState<string | null>(null)
  const open = value !== null || draft !== null
  const text = draft ?? (value === null ? "" : String(value))
  const number = limitNumber(name, text)
  const { min, max } = LIMITS[name]

  function commit() {
    if (number === null) return
    setDraft(null)
    if (number !== value) onSave(number)
  }
  return (
    <SettingRow id={id} label={label} hint={hint}
      below={open && number === null && <span className="t-xs text-[11.5px]">Type a number from {min} to {max}.</span>}>
      {/* A press keeps the focus in the box, so "No limit" does not first save the number typed there. */}
      <div onMouseDown={(e) => e.preventDefault()}>
        <RowSegmented label={label} value={open ? "limit" : "none"} disabled={busy}
          options={[{ value: "none", label: "No limit" }, { value: "limit", label: "Limit" }]}
          onChange={(next) => {
            if (next === "limit") {
              if (!open) setDraft("")
              return
            }
            setDraft(null)
            if (value !== null) onSave(null)
          }} />
      </div>
      {open && (
        <RowInput small aria-label={`${label}, limit`} inputMode="numeric" autoFocus={value === null} value={text}
          bad={text !== "" && number === null} disabled={busy} onChange={(e) => setDraft(e.target.value.trim())}
          onKeyDown={(e) => { if (e.key === "Enter") commit() }} onBlur={commit} />
      )}
    </SettingRow>
  )
}
