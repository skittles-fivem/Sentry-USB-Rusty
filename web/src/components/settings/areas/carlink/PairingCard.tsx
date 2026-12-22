import { copyText } from "@/lib/copyText"
import { useEffect, useState, type ReactNode } from "react"
import { Link } from "react-router-dom"
import { RowInput } from "@/components/settings/rows/RowControls"
import { Callout, RowButton, RowError, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { useAppDialog } from "@/components/ui/useAppDialog"
import { settingsHref } from "@/lib/settings/areas"
import { serviceAdvice, timeWarning, useTimeSync } from "@/lib/timeSync"
import {
  ago, carFromUser, carlink, groupFingerprint, parsePreview, parseView, piTime, vinOffText, type KeyPreview, type View,
} from "./api"
import type { Change } from "./useChanges"

const MONO = "font-mono text-[11.5px] tracking-tight text-slate-200 break-all"

function Fingerprint({ value, label }: { value: string; label: string }) {
  return <code aria-label={label} className={MONO}>{groupFingerprint(value)}</code>
}

/** A pin only applies to mqtts://; the Pi refuses any other address form. */
const pinMissing = (url: string, pin: string | null | undefined) => url.trim().startsWith("mqtts://") && !pin?.trim()

/** The saved link has no pin and the Pi is not connected: the missing pin may be why. */
const savedPinMissing = ({ link, connection }: View) =>
  !!link && pinMissing(link.broker_url, link.spki_pin) && (connection.state === "error" || connection.state === "connecting")

/** A public certificate needs no pin, so this only warns. */
function NoPinWarning() {
  return (
    <Callout tone="amber" title="No certificate pin">
      Without the pin from Sentry Mate's pairing dialog, the Pi can only connect if your Sentry Mate has a publicly
      trusted certificate. Its own default certificate is not one.
    </Callout>
  )
}

/** A required tick box with its sentence. */
function Tick({ checked, onChange, children, disabled }: {
  checked: boolean; onChange: (next: boolean) => void; children: ReactNode; disabled?: boolean
}) {
  return (
    <label className="flex items-start gap-2 text-xs text-slate-200">
      <input type="checkbox" className="mt-0.5" checked={checked} disabled={disabled} onChange={(event) => onChange(event.target.checked)} />
      <span>{children}</span>
    </label>
  )
}

/** D.4: why the clock counts as not synced, and that it clears by itself. */
export function ClockNotSynced() {
  const { sync } = useTimeSync()
  const warning = timeWarning(sync)
  const advice = serviceAdvice(sync)
  return (
    <Callout tone="amber" title="Clock not synced yet">
      Every command is refused until NTP has synced the Pi's clock.
      {sync?.problem !== "no_service" && " This also happens for a few minutes after the clock was set (at start, or from the internet or the car's clock) and clears once NTP has checked it again."}
      {warning && (
        <p className="mt-1.5">
          {warning}. {advice ?? (
            <>Set one under <Link className="underline" to={settingsHref({ area: "display", row: "time-server" })}>Time server</Link>.</>
          )}
        </p>
      )}
    </Callout>
  )
}

/**
 * SPEC-Q64: the way out when the control state cannot be opened. It removes
 * the pairing, the switches, the car codes and the command records; the log
 * and the Pi key stay (moved aside if they cannot be read).
 */
export function ResetCard({ error, onChange }: { error: string | null; onChange: Change }) {
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState<string | null>(null)
  const { confirm, dialog } = useAppDialog()

  async function reset() {
    const ok = await confirm({
      title: "Reset Sentry Mate control",
      message: "Removes the pairing, every switch, every car code and the command records, so you can pair again. The Pi's log and key stay.",
      confirmLabel: "Reset",
      danger: true,
    })
    if (!ok) return
    setBusy(true)
    setFailed(null)
    try {
      await onChange(() => carlink("POST", "/reset", parseView, { confirm: true }))
    } catch (err) {
      setFailed(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <SettingsGroup title="Pairing">
      {dialog}
      <SettingRow id="carlink-pairing" below={<div className="space-y-2">
        <Callout tone="red" title="Sentry Mate control is off">{error ?? "Its state could not be opened."}</Callout>
        <div className="t-xs">The Pi tries again every minute. If it keeps failing, reset it here and pair again.</div>
        {failed && <RowError>{failed}</RowError>}
        <RowButton kind="danger" disabled={busy} onClick={() => { void reset() }}>{busy ? "Resetting..." : "Reset Sentry Mate control"}</RowButton>
      </div>} />
    </SettingsGroup>
  )
}

function NeedsVin() {
  return (
    <Callout tone="amber" title="The Pi needs the car's VIN">
      Set up Bluetooth with the car first (the Pi needs the car's VIN).{" "}
      <Link className="text-blue-400 hover:underline" to={settingsHref({ area: "car", row: "car-ble-pairing" })}>Bluetooth settings</Link>
    </Callout>
  )
}

/**
 * B.2 step 2 on the Pi: the values Sentry Mate's pairing dialog shows, the
 * fingerprint the Pi computes from the pasted key, and the tick that it
 * matches. Re-pairing also shows the Sentry Mate this Pi trusts now and
 * needs a second tick. SPEC-Q56: the spec defines no combined pairing text,
 * so each value has its own field.
 */
export function PairForm({ view, onChange, onPaired, onCancel }: {
  view: View
  onChange: Change
  onPaired?: () => void
  onCancel?: () => void
}) {
  const replacing = view.paired
  const [url, setUrl] = useState(view.link?.broker_url ?? "")
  const [user, setUser] = useState("")
  const [pass, setPass] = useState("")
  const [car, setCar] = useState("")
  const [carTyped, setCarTyped] = useState(false)
  const [key, setKey] = useState("")
  const [pin, setPin] = useState("")
  // The preview, its error and the tick each belong to one key text: a new
  // key hides the old fingerprint and clears its tick.
  const [previewFor, setPreviewFor] = useState<{ key: string; preview: KeyPreview | null; error: string | null } | null>(null)
  const [confirmFor, setConfirmFor] = useState<string | null>(null)
  // The replace tick belongs to the fingerprint it was given for: if the
  // trusted key changes while the form is open (a rotation), it clears.
  const [replaceFor, setReplaceFor] = useState<string | null>(null)
  const replaceConfirm = !!replacing && replaceFor === replacing.sm_fingerprint
  const setReplaceConfirm = (on: boolean) => setReplaceFor(on && replacing ? replacing.sm_fingerprint : null)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const keyText = key.trim()
  const preview = previewFor?.key === keyText ? previewFor.preview : null
  const previewError = previewFor?.key === keyText ? previewFor.error : null
  const confirm = !!preview && confirmFor === keyText
  const setConfirm = (on: boolean) => setConfirmFor(on ? keyText : null)

  useEffect(() => {
    if (!keyText) return
    let current = true
    carlink("POST", "/pair/preview", parsePreview, { sm_key: keyText })
      .then((answer) => { if (current) setPreviewFor({ key: keyText, preview: answer, error: null }) })
      .catch((err: unknown) => {
        if (current) setPreviewFor({ key: keyText, preview: null, error: err instanceof Error ? err.message : String(err) })
      })
    return () => { current = false }
  }, [keyText])

  function typeUser(next: string) {
    setUser(next)
    const slug = carFromUser(next)
    if (!carTyped && slug) setCar(slug)
  }

  const filled = url.trim() && user.trim() && pass && car.trim() && key.trim()
  // B.1a: a login name in Sentry Mate's format names the car; a typed car
  // that differs is refused by the Pi, so Save waits.
  const userCar = carFromUser(user)
  const carMismatch = !!userCar && !!car.trim() && car.trim() !== userCar
  const ready = !!filled && !carMismatch && !!preview && confirm && (!replacing || replaceConfirm) && !saving

  async function save() {
    if (!ready || !preview) return
    setSaving(true)
    setError(null)
    try {
      const body: Record<string, unknown> = {
        broker_url: url.trim(), user: user.trim(), pass, car: car.trim(), sm_key: key.trim(),
        fingerprint: preview.fingerprint, confirm,
      }
      if (pin.trim()) body.spki_pin = pin.trim()
      if (replacing) {
        body.replace_fingerprint = replaceFor
        body.replace_confirm = replaceConfirm
      }
      await onChange(() => carlink("POST", "/pair", parseView, body))
      setPass("")
      onPaired?.()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setSaving(false)
    }
  }

  return (
    <>
      {!view.vin_configured && <SettingRow id="carlink-pairing"><NeedsVin /></SettingRow>}
      <SettingRow id="carlink-pairing" label="Broker URL" hint="mqtts://, Sentry Mate's host and Sentry Mate's web port, as its pairing dialog shows">
        <RowInput aria-label="Broker URL" value={url} placeholder="mqtts://sentrymate.example.com:443" spellCheck={false}
          onChange={(event) => setUrl(event.target.value)} />
      </SettingRow>
      <SettingRow id="carlink-pairing" label="User name" hint="carlink-…, from Sentry Mate's pairing dialog">
        <RowInput aria-label="User name" value={user} spellCheck={false} onChange={(event) => typeUser(event.target.value)} />
      </SettingRow>
      <SettingRow id="carlink-pairing" label="Password" hint="Shown once in Sentry Mate's pairing dialog">
        <RowInput aria-label="Password" type="password" autoComplete="new-password" value={pass} onChange={(event) => setPass(event.target.value)} />
      </SettingRow>
      <SettingRow id="carlink-pairing" label="Car" hint="The car Sentry Mate shows, such as c1">
        <RowInput aria-label="Car" small value={car} spellCheck={false} bad={carMismatch}
          onChange={(event) => { setCarTyped(true); setCar(event.target.value) }} />
      </SettingRow>
      <SettingRow id="carlink-pairing" label="Sentry Mate key" hint="The smk1: text from Sentry Mate's pairing dialog">
        <RowInput aria-label="Sentry Mate key" value={key} placeholder="smk1:…" spellCheck={false} bad={!!previewError}
          onChange={(event) => setKey(event.target.value)} />
      </SettingRow>
      {carMismatch && <SettingRow id="carlink-pairing"><RowError>The car does not match the user name</RowError></SettingRow>}
      <SettingRow id="carlink-pairing" label="Certificate pin" hint="Needed unless your Sentry Mate has a publicly trusted certificate: the TLS SPKI SHA-256 its dialog shows (64 hex digits; colons, spaces and either case are fine)">
        <RowInput aria-label="Certificate pin" value={pin} spellCheck={false} onChange={(event) => setPin(event.target.value)} />
      </SettingRow>
      <SettingRow id="carlink-pairing" below={<div className="space-y-2.5">
        {previewError && <RowError>{previewError}</RowError>}
        {preview && (
          <div className="space-y-1.5 rounded-[10px] border border-white/[0.08] px-3 py-2.5">
            <div className="t-xs">Fingerprint of this key, as the Pi computes it</div>
            <Fingerprint label="Sentry Mate fingerprint" value={preview.fingerprint} />
            <div className="t-xs">Key id {preview.kid}</div>
            {preview.vin_h && <div className="t-xs">Car <span className={MONO}>{preview.vin_h}</span> · must match Sentry Mate</div>}
            <Tick checked={confirm} onChange={setConfirm}>This matches the fingerprint Sentry Mate shows</Tick>
          </div>
        )}
        {replacing && (
          <div className="space-y-1.5 rounded-[10px] border border-red-400/30 px-3 py-2.5">
            <div className="t-xs">The Sentry Mate this Pi trusts now</div>
            <Fingerprint label="Current Sentry Mate fingerprint" value={replacing.sm_fingerprint} />
            <div className="t-xs text-amber-300">
              Pairing again unpairs first: every car code (and the car-code switch), the command records and every
              switch are wiped, and a running auto-relock is dropped, so the car may stay unlocked.
            </div>
            <Tick checked={replaceConfirm} onChange={setReplaceConfirm}>Replace the Sentry Mate this Pi trusts</Tick>
          </div>
        )}
        {filled && pinMissing(url, pin) && <NoPinWarning />}
        {error && <RowError>{error}</RowError>}
        <div className="flex flex-wrap gap-2">
          <RowButton kind="solid" disabled={!ready} onClick={() => { void save() }}>{saving ? "Saving..." : "Save"}</RowButton>
          {onCancel && <RowButton onClick={onCancel}>Cancel</RowButton>}
        </div>
      </div>} />
    </>
  )
}

/** B.3: a new broker password (and the URL, user or pin) typed on the Pi. */
function LinkForm({ view, onChange, onCancel }: { view: View; onChange: Change; onCancel: () => void }) {
  const [url, setUrl] = useState(view.link?.broker_url ?? "")
  const [user, setUser] = useState(view.link?.user ?? "")
  const [pass, setPass] = useState("")
  const [pin, setPin] = useState(view.link?.spki_pin ?? "")
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // An unchanged link that works without a pin gets no warning.
  const warnPin = pinMissing(url, pin)
    && (savedPinMissing(view) || !!view.link?.spki_pin || url.trim() !== view.link?.broker_url)

  async function save() {
    const body: Record<string, string> = {}
    if (url.trim() !== view.link?.broker_url) body.broker_url = url.trim()
    if (user.trim() !== view.link?.user) body.user = user.trim()
    if (pass) body.pass = pass
    if (pin.trim() !== (view.link?.spki_pin ?? "")) body.spki_pin = pin.trim()
    if (!Object.keys(body).length) return onCancel()
    setSaving(true)
    setError(null)
    try {
      await onChange(() => carlink("PUT", "/link", parseView, body))
      onCancel()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setSaving(false)
    }
  }

  return (
    <SettingRow id="carlink-connection" below={<div className="space-y-2">
      <div className="grid gap-2 sm:grid-cols-2">
        <label className="t-xs block">Broker URL
          <RowInput aria-label="New broker URL" className="mt-1" value={url} spellCheck={false} onChange={(event) => setUrl(event.target.value)} />
        </label>
        <label className="t-xs block">User name
          <RowInput aria-label="New user name" className="mt-1" value={user} spellCheck={false} onChange={(event) => setUser(event.target.value)} />
        </label>
        <label className="t-xs block">New password
          <RowInput aria-label="New broker password" className="mt-1" type="password" autoComplete="new-password" value={pass}
            onChange={(event) => setPass(event.target.value)} />
        </label>
        <label className="t-xs block">Certificate pin (empty: none)
          <RowInput aria-label="New certificate pin" className="mt-1" value={pin} spellCheck={false} onChange={(event) => setPin(event.target.value)} />
        </label>
      </div>
      {warnPin && <NoPinWarning />}
      {error && <RowError>{error}</RowError>}
      <div className="flex flex-wrap gap-2">
        <RowButton kind="solid" disabled={saving} onClick={() => { void save() }}>{saving ? "Saving..." : "Save"}</RowButton>
        <RowButton onClick={onCancel}>Cancel</RowButton>
      </div>
    </div>} />
  )
}

function connectionLine(view: View): string {
  const c = view.connection
  switch (c.state) {
    case "connected":
      return [`Connected to ${c.detail ?? "Sentry Mate"}`, piTime(c.since_ms) && `since ${piTime(c.since_ms)}`].filter(Boolean).join(" ")
    case "connecting":
      return "Connecting…"
    case "error":
      return [c.detail ?? "Not connected", c.retry_in_ms !== null && `next try in ${Math.ceil(c.retry_in_ms / 1000)} s`]
        .filter(Boolean).join(" · ")
    default:
      return "Off"
  }
}

/** The pairing: the form while unpaired, else what was paired and its actions. */
export function PairingCard({ view, now, onChange }: { view: View; now: number; onChange: Change }) {
  const [mode, setMode] = useState<"show" | "link" | "repair">("show")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [copied, setCopied] = useState(false)
  const { confirm, dialog } = useAppDialog()
  const paired = view.paired

  if (!paired) {
    return (
      <SettingsGroup title="Pairing">
        <PairForm view={view} onChange={onChange} />
      </SettingsGroup>
    )
  }

  async function act(path: "/pi-key" | "/pair", method: "POST" | "DELETE") {
    setBusy(true)
    setError(null)
    try {
      await onChange(() => carlink(method, path, parseView, { confirm: true }))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  async function newPiKey() {
    const ok = await confirm({
      title: "New Pi key",
      message: "Sentry Mate will reject this Pi until you paste the new key there.",
      confirmLabel: "Make a new key",
      danger: true,
    })
    if (ok) await act("/pi-key", "POST")
  }

  async function unpair() {
    const ok = await confirm({
      title: "Unpair from Sentry Mate",
      message: view.relock_watches > 0
        ? "An auto-relock is running: unpairing drops it and the car may stay unlocked. Unpairing also removes the pairing, the command records and every car code, and turns the master switch and every group off. The limits, the Pi's key and the Pi's log stay."
        : "Removes the pairing, the command records and every car code, and turns the master switch and every group off. A running auto-relock would be dropped (the car may stay unlocked). The limits, the Pi's key and the Pi's log stay.",
      confirmLabel: "Unpair",
      danger: true,
    })
    if (ok) await act("/pair", "DELETE")
  }

  async function copy() {
    if (!paired) return
    const ok = await copyText(paired.pi_key)
    setCopied(ok)
    if (!ok) setError("Copy failed: select the key text and copy it by hand.")
  }

  const c = view.connection
  const noPin = savedPinMissing(view)
  const dropReasons = Object.entries(view.drops.reasons).map(([reason, count]) => `${reason} ${count}`).join(", ")

  return (
    <SettingsGroup title="Pairing">
      {dialog}
      <SettingRow id="carlink-pairing" label="Car" hint={`Sentry Mate car ${paired.car}`}>
        <span className="text-xs text-slate-200">{paired.car}</span>
      </SettingRow>
      <SettingRow id="carlink-pairing" label="Car VIN check" hint="must match Sentry Mate"
        below={vinOffText(paired) && (
          <Callout tone="red" title="Control is off">{vinOffText(paired)}</Callout>
        )}>
        <code className={MONO}>{paired.vin_h}</code>
      </SettingRow>
      <SettingRow id="carlink-pairing" label="Sentry Mate fingerprint"
        hint={`Key id ${paired.sm_kid}. Sentry Mate rotates its own key; the new one shows here once this Pi has pinned it.`}>
        <Fingerprint label="Sentry Mate fingerprint" value={paired.sm_fingerprint} />
      </SettingRow>
      <SettingRow id="carlink-pi-key" label="This Pi's key" hint="Paste this into Sentry Mate's pairing dialog"
        below={<div className="space-y-1">
          <code aria-label="Pi key" className={`block ${MONO}`}>{paired.pi_key}</code>
          <div className="t-xs">Fingerprint <Fingerprint label="Pi fingerprint" value={paired.pi_fingerprint} /></div>
        </div>}>
        <RowButton onClick={() => { void copy() }}>{copied ? "Copied" : "Copy"}</RowButton>
      </SettingRow>
      <SettingRow id="carlink-connection" label="Connection" hint={connectionLine(view)}
        below={(!view.clock_synced || noPin) && <div className="space-y-2">
          {!view.clock_synced && <ClockNotSynced />}
          {noPin && mode === "show" && <NoPinWarning />}
        </div>}>
        <span className="text-xs text-slate-400">{c.state === "connected" ? "Connected" : c.state === "error" ? "Not connected" : c.state === "connecting" ? "Connecting" : "Off"}</span>
      </SettingRow>
      <SettingRow id="carlink-connection" label="Sentry Mate last checked this Pi" hint={view.clock_synced ? "Clock synced" : "Clock not synced"}>
        <span className="text-xs text-slate-300">{ago(c.last_ping_ms, now) ?? "Not yet"}</span>
      </SettingRow>
      <SettingRow id="carlink-connection" label="Messages"
        hint={`${c.outbox} waiting to send${c.outbox_dropped ? `, ${c.outbox_dropped} dropped from the queue` : ""} · ${view.drops.count} ignored${dropReasons ? ` (${dropReasons})` : ""}`} />
      {mode === "link" && <LinkForm view={view} onChange={onChange} onCancel={() => setMode("show")} />}
      {mode === "repair" && <PairForm view={view} onChange={onChange} onPaired={() => setMode("show")} onCancel={() => setMode("show")} />}
      {mode === "show" && (
        <SettingRow id="carlink-pairing" below={<div className="space-y-2">
          {error && <RowError>{error}</RowError>}
          <div className="flex flex-wrap gap-2">
            <RowButton disabled={busy} onClick={() => setMode("link")}>Change broker password</RowButton>
            <RowButton disabled={busy} onClick={() => setMode("repair")}>Pair again</RowButton>
            <RowButton kind="danger" disabled={busy} onClick={() => { void newPiKey() }}>New Pi key</RowButton>
            <RowButton kind="danger" disabled={busy} onClick={() => { void unpair() }}>Unpair</RowButton>
          </div>
        </div>} />
      )}
    </SettingsGroup>
  )
}
