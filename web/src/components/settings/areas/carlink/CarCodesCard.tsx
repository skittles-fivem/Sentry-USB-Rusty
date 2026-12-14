import { useState } from "react"
import { RowInput } from "@/components/settings/rows/RowControls"
import { Callout, RowButton, RowError, RowSwitch, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { Modal } from "@/components/ui/Modal"
import { useAppDialog } from "@/components/ui/useAppDialog"
import { carlink, parseEnrol, parseView, piTime, svgDataUrl, type EnrolStart, type View } from "./api"
import { TRUST_POINTS } from "./trustText"
import type { Change } from "./useChanges"

/** B.5 Add person: the QR and the secret, shown once, and the code that finishes it. */
function EnrolDialog({ start, onClose, onChange }: { start: EnrolStart; onClose: () => void; onChange: Change }) {
  const [code, setCode] = useState("")
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const valid = /^[0-9]{6}$/.test(code)

  async function finish() {
    if (!valid || saving) return
    setSaving(true)
    setError(null)
    try {
      await onChange(() => carlink("POST", "/car-codes/finish", parseView, { token: start.token, code }))
      onClose()
    } catch (err) {
      // B.5: a code is never tried twice; the next one comes within 30 s.
      setError(`${(err instanceof Error ? err.message : String(err)).replace(/\.$/, "")}. Wait for a new code`)
      setCode("")
    } finally {
      setSaving(false)
    }
  }

  return (
    <Modal title="Add a person" size="sm" onClose={onClose}
      footer={<div className="flex justify-end gap-2">
        <RowButton onClick={onClose}>Cancel</RowButton>
        <RowButton kind="solid" disabled={!valid || saving} onClick={() => { void finish() }}>{saving ? "Checking..." : "Finish"}</RowButton>
      </div>}>
      <div className="space-y-3 text-sm text-slate-300">
        <p>Scan this into an authenticator app, then type the code it shows. It is shown only now.</p>
        <img alt="Car code QR" src={svgDataUrl(start.qr_svg)} className="mx-auto h-48 w-48 rounded-lg bg-white p-1" />
        <div>
          <div className="t-xs">Or type this secret</div>
          <code aria-label="Car code secret" className="block break-all font-mono text-xs text-slate-100">{start.secret}</code>
        </div>
        <div className="t-xs">Slot id {start.slot} (give it to Sentry Mate's admin)</div>
        <form onSubmit={(event) => { event.preventDefault(); void finish() }}>
          <label className="t-xs block">Code from the app
            <RowInput aria-label="Code from the app" className="mt-1" inputMode="numeric" autoComplete="one-time-code" maxLength={6}
              value={code} onChange={(event) => setCode(event.target.value.replace(/\D/g, ""))} />
          </label>
        </form>
        {error && <RowError>{error}</RowError>}
      </div>
    </Modal>
  )
}

/** The Pi-held second factor (B.5): the switch, the people and Add person. Works paired or not. */
export function CarCodesCard({ view, now, onChange }: { view: View; now: number; onChange: Change }) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // Dropped (and so forgotten) when the dialog closes.
  const [enrol, setEnrol] = useState<EnrolStart | null>(null)
  const { confirm, prompt, dialog } = useAppDialog()
  const cc = view.car_codes
  const none = cc.slots.length === 0

  async function run(...change: Parameters<Change>) {
    setBusy(true)
    setError(null)
    try {
      await onChange(...change)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  async function addPerson() {
    const label = await prompt({ title: "Add a person", label: "Name (kept on this Pi only)", placeholder: "Anna", confirmLabel: "Next" })
    if (!label?.trim()) return
    setBusy(true)
    setError(null)
    try {
      setEnrol(await carlink("POST", "/car-codes", parseEnrol, { label: label.trim() }))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  async function remove(slot: { id: string; label: string }) {
    const ok = await confirm({
      title: `Remove ${slot.label}`,
      message: "Their car code stops working on this Pi at once. Sentry Mate cannot undo this.",
      confirmLabel: "Remove",
      danger: true,
    })
    if (ok) await run(() => carlink("DELETE", `/car-codes/${encodeURIComponent(slot.id)}`, parseView, {}))
  }

  const carCodeOff = TRUST_POINTS.find((point) => point.label === "Car code")!
  return (
    <SettingsGroup title="Car codes">
      {dialog}
      {enrol && <EnrolDialog start={enrol} onChange={onChange} onClose={() => setEnrol(null)} />}
      <SettingRow id="carlink-car-code-required" label="Require a car code for risky commands"
        hint={none ? "Add a person first" : "Only this switch protects against a hacked Sentry Mate."}
        below={!cc.required && <Callout tone="amber">{carCodeOff.label} {carCodeOff.text}</Callout>}>
        <RowSwitch label="Require a car code for risky commands" checked={cc.required} disabled={busy || (none && !cc.required)}
          onChange={(next) => {
            void run(() => carlink("PUT", "/car-codes/required", parseView, { on: next }),
              (now) => ({ ...now, car_codes: { ...now.car_codes, required: next } }))
          }} />
      </SettingRow>
      {cc.slots.map((slot) => {
        const last = cc.required && cc.slots.length === 1
        const locked = slot.locked_until_ms && slot.locked_until_ms > now ? piTime(slot.locked_until_ms) : null
        return (
          <SettingRow key={slot.id} id="carlink-car-codes" label={slot.label}
            hint={[`${slot.id} · give this id to Sentry Mate's admin`, locked && `Locked until ${locked}`].filter(Boolean).join(" · ")}
            below={last && <p className="t-xs">Turn off Require a car code first</p>}>
            <RowButton kind="danger" aria-label={`Remove ${slot.label}`} disabled={busy || last} onClick={() => { void remove(slot) }}>
              Remove
            </RowButton>
          </SettingRow>
        )
      })}
      <SettingRow id="carlink-car-codes" label={none ? "No one has a car code yet" : `${cc.slots.length} of ${cc.max} people`}
        hint={none ? undefined : "Each code works once, even when the command is then refused (limit, busy, repeat): wait for a new code (at most 30 s)."}
        below={error && <RowError>{error}</RowError>}>
        <RowButton kind="primary" disabled={busy || cc.slots.length >= cc.max} onClick={() => { void addPerson() }}>Add person</RowButton>
      </SettingRow>
    </SettingsGroup>
  )
}
