import { useCallback, useEffect, useRef, useState, type ReactNode } from "react"
import { Link } from "react-router-dom"
import {
  AddIcon,
  CachedIcon,
  DeleteIcon,
  DeviceThermostatIcon,
  EditIcon,
  EvStationIcon,
  ExpandMoreIcon,
  LocalFireDepartmentIcon,
  LocationOnIcon,
  ProgressActivityIcon,
} from "@/components/icons"
import { Modal } from "@/components/ui/Modal"
import { SegPicker } from "@/components/ui/SegPicker"
import { Toggle } from "@/components/ui/Toggle"
import { settingsHref } from "@/lib/settings/areas"
import { useUnits } from "@/lib/units"
import { cn } from "@/lib/utils"
import {
  DAY_LABELS,
  EVERY_DAY,
  WEEKDAYS,
  WEEKENDS,
  WINTER_DEFAULTS,
  chargeTimes,
  dayOn,
  daySummary,
  fToInput,
  formatAge,
  formatCoords,
  formatTempC,
  formatTempF,
  formatUnixClock,
  gearText,
  inputToF,
  inputToMinutes,
  manualPreconStatusText,
  minutesToInput,
  mqttStateText,
  pluggedInText,
  preconditionTimes,
  scheduleTitle,
  toggleDay,
  validateCharge,
  validatePrecondition,
  validateWinter,
  WINTER_METHODS,
  winterChanges,
  winterModeText,
  winterStateText,
  winterWindowText,
  type CarLocation,
  type ChargeSchedule,
  type PreconditionSchedule,
  type ScheduleKind,
  type SchedulesResponse,
  type WinterMethod,
  type WinterMode,
  type WinterResponse,
  type WinterSettings,
} from "@/lib/schedules"

const inputClass =
  "w-full rounded-lg border border-white/10 bg-white/5 px-3 py-2 text-sm text-slate-100 placeholder:text-slate-600 [color-scheme:dark] focus:border-blue-500/50 focus:outline-none disabled:opacity-50"
const primaryButton =
  "rounded-lg bg-blue-500 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-blue-400 disabled:opacity-40"
const secondaryButton =
  "inline-flex items-center gap-1.5 rounded-lg border border-white/10 bg-white/5 px-3 py-1.5 text-xs font-medium text-slate-300 transition-colors hover:bg-white/10 disabled:opacity-40"
const iconButton =
  "inline-flex h-8 w-8 items-center justify-center rounded-lg text-slate-400 transition-colors hover:bg-white/10 hover:text-slate-100 disabled:opacity-40"

type AnySchedule = ChargeSchedule | PreconditionSchedule

async function readBody(res: Response): Promise<Record<string, unknown>> {
  try {
    const body: unknown = await res.json()
    return body && typeof body === "object" ? body as Record<string, unknown> : {}
  } catch {
    return {}
  }
}

function errorText(body: Record<string, unknown>, fallback: string): string {
  return typeof body.error === "string" && body.error ? body.error : fallback
}

type ListState =
  | { kind: "loading" }
  | { kind: "ready"; data: SchedulesResponse }
  | { kind: "asleep"; message: string }
  | { kind: "blocked"; message: string }
  | { kind: "error"; message: string }

export default function Schedules() {
  const [list, setList] = useState<ListState>({ kind: "loading" })
  const [refreshing, setRefreshing] = useState(false)
  const [editor, setEditor] = useState<EditorTarget | null>(null)
  const [deleting, setDeleting] = useState<{ kind: ScheduleKind; schedule: AnySchedule } | null>(null)
  const [busyKey, setBusyKey] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)
  // Only the newest load may write the list, so a slow earlier answer can't
  // bring back a schedule that was just deleted.
  const loadSeq = useRef(0)

  const load = useCallback(async (wake: boolean) => {
    const seq = ++loadSeq.current
    setRefreshing(true)
    try {
      const res = await fetch(`/api/schedules${wake ? "?wake=1" : ""}`, { cache: "no-store" })
      const body = await readBody(res)
      if (seq !== loadSeq.current) return
      if (res.ok) setList({ kind: "ready", data: body as unknown as SchedulesResponse })
      else if (res.status === 502 && body.asleep === true) setList({ kind: "asleep", message: errorText(body, "The car is asleep.") })
      else if (res.status === 409) setList({ kind: "blocked", message: errorText(body, "The Pi's Bluetooth key isn't ready.") })
      else setList({ kind: "error", message: errorText(body, `Couldn't load schedules (${res.status}).`) })
    } catch {
      if (seq === loadSeq.current) setList({ kind: "error", message: "Couldn't reach the Pi. Try again." })
    } finally {
      if (seq === loadSeq.current) setRefreshing(false)
    }
  }, [])

  useEffect(() => {
    const first = setTimeout(() => void load(false), 0)
    return () => clearTimeout(first)
  }, [load])

  async function save(kind: ScheduleKind, schedule: AnySchedule): Promise<string | null> {
    try {
      const res = await fetch(`/api/schedules/${kind}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(schedule),
      })
      const body = await readBody(res)
      if (!res.ok || body.ok === false) return errorText(body, `Couldn't save the schedule (${res.status}).`)
      return null
    } catch {
      return "Couldn't reach the Pi. Try again."
    }
  }

  async function toggleEnabled(kind: ScheduleKind, schedule: AnySchedule) {
    const key = `${kind}-${schedule.id}`
    setBusyKey(key)
    setActionError(null)
    const failure = await save(kind, { ...schedule, enabled: !schedule.enabled })
    setBusyKey(null)
    if (failure) setActionError(failure)
    void load(false)
  }

  async function confirmDelete() {
    if (!deleting) return
    const { kind, schedule } = deleting
    setBusyKey(`${kind}-${schedule.id}`)
    setActionError(null)
    try {
      const res = await fetch(`/api/schedules/${kind}/${schedule.id}`, { method: "DELETE" })
      const body = await readBody(res)
      if (!res.ok || body.ok === false) setActionError(errorText(body, `Couldn't delete the schedule (${res.status}).`))
    } catch {
      setActionError("Couldn't reach the Pi. Try again.")
    }
    setBusyKey(null)
    setDeleting(null)
    void load(false)
  }

  const data = list.kind === "ready" ? list.data : null

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between gap-3">
        <div>
          <h1 className="text-2xl font-bold text-slate-100">Schedules</h1>
          <p className="mt-1 text-sm text-slate-500">
            The Tesla app's charge and precondition schedules, through your Pi's key.
          </p>
        </div>
        <button type="button" className={secondaryButton} onClick={() => void load(false)} disabled={refreshing}>
          <CachedIcon className={cn("h-4 w-4", refreshing && "animate-spin")} />
          Refresh
        </button>
      </div>

      {list.kind === "loading" && (
        <div className="glass-card flex items-center gap-2 p-4 text-sm text-slate-400">
          <ProgressActivityIcon className="h-4 w-4 animate-spin" /> Loading schedules…
        </div>
      )}
      {list.kind === "asleep" && (
        <div className="glass-card flex flex-col gap-3 p-4 sm:flex-row sm:items-center sm:justify-between">
          <div>
            <div className="t-md">The car is asleep.</div>
            <div className="t-xs mt-0.5">Waking it lets the Pi read its schedules.</div>
          </div>
          <button type="button" className={primaryButton} disabled={refreshing} onClick={() => void load(true)}>
            {refreshing ? "Waking…" : "Wake and load"}
          </button>
        </div>
      )}
      {list.kind === "blocked" && (
        <div className="glass-card p-4">
          <div className="t-md text-amber-300">{list.message}</div>
          <div className="t-xs mt-1">
            Check Bluetooth pairing in{" "}
            <Link className="text-blue-400 hover:underline" to={settingsHref({ area: "car", row: "car-ble-pairing" })}>Settings</Link>.
          </div>
        </div>
      )}
      {list.kind === "error" && (
        <div className="glass-card p-4 text-sm text-red-300" role="alert">{list.message}</div>
      )}

      {actionError && (
        <div className="rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">
          {actionError}
        </div>
      )}

      {data && (
        <>
          <ScheduleSection
            title="Charge schedules"
            icon={<EvStationIcon className="h-4 w-4 text-emerald-400" />}
            count={data.charge.length}
            max={data.maxCharge}
            empty="No charge schedules."
          >
            {data.charge.map(s => (
              <ScheduleRow key={`charge-${s.id}`} kind="charge" schedule={s} times={chargeTimes(s)}
                busy={busyKey === `charge-${s.id}`}
                onToggle={() => void toggleEnabled("charge", s)}
                onEdit={() => setEditor({ kind: "charge", schedule: s })}
                onDelete={() => setDeleting({ kind: "charge", schedule: s })} />
            ))}
          </ScheduleSection>
          <ScheduleSection
            title="Precondition schedules"
            icon={<DeviceThermostatIcon className="h-4 w-4 text-sky-400" />}
            count={data.precondition.length}
            max={data.maxPrecondition}
            empty="No precondition schedules."
          >
            {data.precondition.map(s => (
              <ScheduleRow key={`precondition-${s.id}`} kind="precondition" schedule={s} times={preconditionTimes(s)}
                busy={busyKey === `precondition-${s.id}`}
                onToggle={() => void toggleEnabled("precondition", s)}
                onEdit={() => setEditor({ kind: "precondition", schedule: s })}
                onDelete={() => setDeleting({ kind: "precondition", schedule: s })} />
            ))}
          </ScheduleSection>
          <div>
            <button type="button" className={cn(primaryButton, "inline-flex items-center gap-1.5")}
              onClick={() => setEditor({ kind: null, schedule: null })}>
              <AddIcon className="h-4 w-4" /> Add schedule
            </button>
          </div>
        </>
      )}

      <WinterCard />

      {editor && data && (
        <ScheduleEditor
          target={editor}
          data={data}
          onClose={() => setEditor(null)}
          onSave={save}
          onSaved={() => { setEditor(null); void load(false) }}
        />
      )}

      {deleting && (
        <Modal title="Delete schedule?" size="sm" onClose={() => setDeleting(null)}
          footer={
            <div className="flex justify-end gap-2">
              <button type="button" className={secondaryButton} onClick={() => setDeleting(null)}>Cancel</button>
              <button type="button" disabled={busyKey !== null}
                className="rounded-lg bg-red-500 px-4 py-2 text-sm font-medium text-white hover:bg-red-400 disabled:opacity-40"
                onClick={() => void confirmDelete()}>
                Delete
              </button>
            </div>
          }>
          <p className="t-sm">
            “{scheduleTitle(deleting.kind, deleting.schedule.name)}” will be removed from the car.
          </p>
        </Modal>
      )}
    </div>
  )
}

function ScheduleSection({ title, icon, count, max, empty, children }: {
  title: string
  icon: ReactNode
  count: number
  max: number | null
  empty: string
  children: ReactNode
}) {
  return (
    <section className="glass-card p-4">
      <div className="mb-3 flex items-center justify-between gap-2">
        <h2 className="flex items-center gap-2 text-sm font-semibold text-slate-200">{icon}{title}</h2>
        {max != null && <span className="t-xs">{count} of {max}</span>}
      </div>
      {count === 0 ? <p className="t-sm text-slate-500">{empty}</p> : <ul className="divide-y divide-white/5">{children}</ul>}
    </section>
  )
}

function ScheduleRow({ kind, schedule, times, busy, onToggle, onEdit, onDelete }: {
  kind: ScheduleKind
  schedule: AnySchedule
  times: string
  busy: boolean
  onToggle: () => void
  onEdit: () => void
  onDelete: () => void
}) {
  const title = scheduleTitle(kind, schedule.name)
  return (
    <li className="flex items-center gap-3 py-2.5">
      <div className={cn("min-w-0 flex-1", !schedule.enabled && "opacity-60")}>
        <div className="t-md truncate">{title}</div>
        <div className="t-xs mt-0.5">{daySummary(schedule.daysOfWeek, schedule.oneTime)} · {times}</div>
      </div>
      <input type="checkbox" className="toggle-switch" checked={schedule.enabled} disabled={busy}
        aria-label={`${title} enabled`} onChange={onToggle} />
      <button type="button" className={iconButton} aria-label={`Edit ${title}`} onClick={onEdit} disabled={busy}>
        <EditIcon className="h-4 w-4" />
      </button>
      <button type="button" className={iconButton} aria-label={`Delete ${title}`} onClick={onDelete} disabled={busy}>
        <DeleteIcon className="h-4 w-4" />
      </button>
    </li>
  )
}

// ─── Add / edit ──────────────────────────────────────────────────────────────

type EditorTarget =
  | { kind: null; schedule: null }
  | { kind: "charge"; schedule: ChargeSchedule }
  | { kind: "precondition"; schedule: PreconditionSchedule }

interface Draft {
  kind: ScheduleKind
  name: string
  days: number
  oneTime: boolean
  enabled: boolean
  startEnabled: boolean
  start: string
  endEnabled: boolean
  end: string
  readyBy: string
  latitude: string
  longitude: string
  // Where the location came from, so the form can say it in words.
  where: "car" | "schedule" | "manual"
}

function initialDraft(target: EditorTarget, car: CarLocation | null): Draft {
  const base: Draft = {
    kind: "charge", name: "", days: EVERY_DAY, oneTime: false, enabled: true,
    startEnabled: true, start: "23:00", endEnabled: false, end: "06:00", readyBy: "07:30",
    latitude: car ? String(car.latitude) : "", longitude: car ? String(car.longitude) : "",
    where: car ? "car" : "manual",
  }
  if (!target.schedule) return base
  const s = target.schedule
  const shared = {
    ...base, kind: target.kind, name: s.name, days: s.daysOfWeek, oneTime: s.oneTime, enabled: s.enabled,
    latitude: String(s.latitude), longitude: String(s.longitude),
    where: car ? "schedule" as const : "manual" as const,
  }
  if (target.kind === "charge") {
    const c = target.schedule
    return { ...shared, startEnabled: c.startEnabled, start: minutesToInput(c.startTime), endEnabled: c.endEnabled, end: minutesToInput(c.endTime) }
  }
  return { ...shared, readyBy: minutesToInput(target.schedule.preconditionTime) }
}

function draftToSchedule(draft: Draft, id: number): AnySchedule {
  const common = {
    id, name: draft.name.trim(), daysOfWeek: draft.days & EVERY_DAY, oneTime: draft.oneTime,
    enabled: draft.enabled,
    latitude: draft.latitude.trim() === "" ? Number.NaN : Number(draft.latitude),
    longitude: draft.longitude.trim() === "" ? Number.NaN : Number(draft.longitude),
  }
  if (draft.kind === "charge") {
    return {
      ...common,
      startEnabled: draft.startEnabled, startTime: inputToMinutes(draft.start) ?? -1,
      endEnabled: draft.endEnabled, endTime: inputToMinutes(draft.end) ?? -1,
    }
  }
  return { ...common, preconditionTime: inputToMinutes(draft.readyBy) ?? -1 }
}

function ScheduleEditor({ target, data, onClose, onSave, onSaved }: {
  target: EditorTarget
  data: SchedulesResponse
  onClose: () => void
  onSave: (kind: ScheduleKind, schedule: AnySchedule) => Promise<string | null>
  onSaved: () => void
}) {
  const car = data.carLocation
  const [draft, setDraft] = useState<Draft>(() => initialDraft(target, car))
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const adding = target.schedule === null
  const update = (patch: Partial<Draft>) => { setDraft(d => ({ ...d, ...patch })); setError(null) }

  const count = draft.kind === "charge" ? data.charge.length : data.precondition.length
  const max = draft.kind === "charge" ? data.maxCharge : data.maxPrecondition
  const full = adding && max != null && count >= max

  async function submit() {
    const schedule = draftToSchedule(draft, target.schedule?.id ?? 0)
    const invalid = draft.kind === "charge"
      ? validateCharge(schedule as ChargeSchedule)
      : validatePrecondition(schedule as PreconditionSchedule)
    if (invalid) { setError(invalid); return }
    setSaving(true)
    const failure = await onSave(draft.kind, schedule)
    setSaving(false)
    if (failure) setError(failure)
    else onSaved()
  }

  return (
    <Modal title={adding ? "Add schedule" : "Edit schedule"} onClose={onClose} dismissable={!saving}
      footer={
        <div className="flex items-center justify-end gap-2">
          <button type="button" className={secondaryButton} onClick={onClose} disabled={saving}>Cancel</button>
          <button type="button" className={primaryButton} onClick={() => void submit()} disabled={saving || full}>
            {saving ? "Saving…" : "Save"}
          </button>
        </div>
      }>
      <div className="space-y-4">
        {adding && (
          <Field label="Type">
            <SegPicker<ScheduleKind>
              value={draft.kind}
              onChange={kind => update({ kind })}
              options={[{ value: "charge", label: "Charge" }, { value: "precondition", label: "Precondition" }]}
            />
            {full && <p className="t-xs mt-1 text-amber-300">The car already has {max} of these. Delete one first.</p>}
          </Field>
        )}

        <Field label="Name">
          <input type="text" className={inputClass} value={draft.name} maxLength={40}
            placeholder={draft.kind === "charge" ? "Charge" : "Precondition"}
            onChange={e => update({ name: e.target.value })} aria-label="Name" />
        </Field>

        <Field label="Repeat">
          <SegPicker<"weekly" | "once">
            value={draft.oneTime ? "once" : "weekly"}
            onChange={v => update({ oneTime: v === "once" })}
            options={[{ value: "weekly", label: "Weekly" }, { value: "once", label: "One time" }]}
          />
        </Field>

        {!draft.oneTime && (
          <Field label="Days">
            <DayChips value={draft.days} onChange={days => update({ days })} />
          </Field>
        )}

        {draft.kind === "charge" ? (
          <div className="space-y-3">
            <TimeRow label="Start time" enabled={draft.startEnabled} value={draft.start}
              onEnabled={startEnabled => update({ startEnabled })} onValue={start => update({ start })} />
            <TimeRow label="End time" enabled={draft.endEnabled} value={draft.end}
              onEnabled={endEnabled => update({ endEnabled })} onValue={end => update({ end })} />
          </div>
        ) : (
          <Field label="Ready by">
            <input type="time" className={cn(inputClass, "w-auto")} value={draft.readyBy} aria-label="Ready by"
              onChange={e => update({ readyBy: e.target.value })} />
          </Field>
        )}
        <p className="t-xs -mt-2">Times are the car's local time.</p>

        <Field label="Location">
          {draft.where === "manual" ? (
            <div className="flex gap-2">
              <input type="number" inputMode="decimal" step="any" className={inputClass} placeholder="Latitude"
                aria-label="Latitude" value={draft.latitude} onChange={e => update({ latitude: e.target.value })} />
              <input type="number" inputMode="decimal" step="any" className={inputClass} placeholder="Longitude"
                aria-label="Longitude" value={draft.longitude} onChange={e => update({ longitude: e.target.value })} />
            </div>
          ) : (
            <div className="flex flex-wrap items-center gap-2">
              <LocationOnIcon className="h-4 w-4 text-slate-400" />
              <div className="min-w-0 flex-1">
                <div className="t-sm">{draft.where === "car" ? "Car's current location" : "This schedule's location"}</div>
                <div className="t-xs">{formatCoords(Number(draft.latitude), Number(draft.longitude))}</div>
              </div>
              {draft.where === "schedule" && car && (
                <button type="button" className={secondaryButton}
                  onClick={() => update({ where: "car", latitude: String(car.latitude), longitude: String(car.longitude) })}>
                  Use car's current location
                </button>
              )}
            </div>
          )}
        </Field>

        {error && <p className="rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">{error}</p>}
      </div>
    </Modal>
  )
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div>
      <div className="mb-1.5 text-[10px] font-semibold uppercase tracking-wide text-slate-400">{label}</div>
      {children}
    </div>
  )
}

function TimeRow({ label, enabled, value, onEnabled, onValue }: {
  label: string
  enabled: boolean
  value: string
  onEnabled: (next: boolean) => void
  onValue: (next: string) => void
}) {
  return (
    <div className="flex items-center gap-3">
      <div className="flex-1">
        <Toggle label={label} checked={enabled} onChange={onEnabled} />
      </div>
      <input type="time" className={cn(inputClass, "w-auto")} value={value} disabled={!enabled}
        aria-label={label} onChange={e => onValue(e.target.value)} />
    </div>
  )
}

/** Day-of-week chips plus Every day / Weekdays / Weekends shortcuts, for a Sunday-in-bit-0 mask. */
function DayChips({ value, onChange, disabled }: { value: number; onChange: (mask: number) => void; disabled?: boolean }) {
  return (
    <>
      <div className="flex flex-wrap gap-1">
        {DAY_LABELS.map((label, day) => {
          const on = dayOn(value, day)
          return (
            <button key={label} type="button" aria-pressed={on} disabled={disabled}
              onClick={() => onChange(toggleDay(value, day))}
              className={cn(
                "min-w-[2.75rem] rounded-lg border px-2 py-1.5 text-xs font-medium transition-colors disabled:opacity-50",
                on ? "border-blue-500/40 bg-blue-500/10 text-blue-400" : "border-white/10 bg-white/[0.02] text-slate-400 hover:bg-white/[0.05]",
              )}>
              {label}
            </button>
          )
        })}
      </div>
      <div className="mt-2 flex flex-wrap gap-3 text-xs">
        {([["Every day", EVERY_DAY], ["Weekdays", WEEKDAYS], ["Weekends", WEEKENDS]] as const).map(([label, mask]) => (
          <button key={label} type="button" className="text-blue-400 hover:underline disabled:opacity-50" disabled={disabled}
            onClick={() => onChange(mask)}>
            {label}
          </button>
        ))}
      </div>
    </>
  )
}

// ─── Winter warm-up ──────────────────────────────────────────────────────────

const METHOD_HELP: Record<WinterMethod, string> = {
  manual: "Heats just the battery, without the cabin. Needs car software 2026.44 or newer.",
  climate: "Turns on cabin climate; a plugged-in car warms the battery too.",
  max: "Full heat to cabin and battery. Uses the most energy.",
}

const METHOD_NAMES: Record<WinterMethod, string> = {
  manual: "Manual battery preconditioning",
  climate: "Climate",
  max: "Max (Defrost)",
}

const POLL_MS = 15_000

/** Sends one start or stop now, ignoring the window and temperatures, so a
 *  heat method can be tried by hand. */
function WinterTest({ savedMethod }: { savedMethod: WinterMethod }) {
  const [method, setMethod] = useState<WinterMethod>(savedMethod)
  const [busy, setBusy] = useState<"start" | "stop" | null>(null)
  const [result, setResult] = useState<{ ok: boolean, text: string } | null>(null)

  async function send(action: "start" | "stop") {
    setBusy(action)
    setResult(null)
    try {
      const res = await fetch("/api/winter-precondition/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action, method }),
      })
      const body = await readBody(res)
      if (!res.ok) { setResult({ ok: false, text: errorText(body, `Failed (${res.status}).`) }); return }
      setResult({ ok: true, text: action === "start" ? "Started. The car accepted it." : "Stopped. The car accepted it." })
    } catch {
      setResult({ ok: false, text: "Couldn't reach the Pi. Try again." })
    } finally {
      setBusy(null)
    }
  }

  return (
    <div className="space-y-2 rounded-lg border border-white/5 bg-white/[0.02] p-3">
      <p className="text-sm font-medium text-slate-200">Test now</p>
      <p className="text-xs text-slate-500">Starts or stops heating right away, ignoring the time window and temperatures. Wakes the car if needed. Remember to stop it.</p>
      <SegPicker<WinterMethod>
        value={method}
        onChange={setMethod}
        options={WINTER_METHODS.map(m => ({ value: m, label: METHOD_NAMES[m] }))}
      />
      <div className="flex flex-wrap gap-2">
        <button type="button" className={primaryButton} onClick={() => void send("start")} disabled={busy != null}>
          {busy === "start" ? "Starting…" : "Start heating"}
        </button>
        <button type="button" className={secondaryButton} onClick={() => void send("stop")} disabled={busy != null}>
          {busy === "stop" ? "Stopping…" : "Stop heating"}
        </button>
      </div>
      {result && <p className={cn("text-sm", result.ok ? "text-emerald-300" : "text-red-300")} role={result.ok ? "status" : "alert"}>{result.text}</p>}
    </div>
  )
}

function WinterCard() {
  const { tempF } = useUnits()
  const [server, setServer] = useState<WinterResponse | null>(null)
  const [draft, setDraft] = useState<WinterSettings>(WINTER_DEFAULTS)
  // Typed text for the two temperatures, in the user's unit; the Pi stores
  // °F. Null until typed in, so an untouched field keeps the exact saved °F
  // (40°F shows as 4°C, which reads back as 39°F) and follows a unit change.
  const [lowText, setLowText] = useState<string | null>(null)
  const [highText, setHighText] = useState<string | null>(null)
  const [targetText, setTargetText] = useState<string | null>(null)
  const [pass, setPass] = useState("")
  const [clearPass, setClearPass] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [saveError, setSaveError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)

  const saved = server?.settings ?? null
  const lowF = lowText == null ? draft.lowF : inputToF(lowText, tempF)
  const highF = highText == null ? draft.highF : inputToF(highText, tempF)
  const targetF = targetText == null ? draft.targetF : inputToF(targetText, tempF)
  const merged: WinterSettings = { ...draft, lowF: lowF ?? Number.NaN, highF: highF ?? Number.NaN, targetF: targetF ?? Number.NaN }
  const changes = saved ? winterChanges(saved, merged) : {}
  const dirty = Object.keys(changes).length > 0 || pass !== "" || clearPass
  // Polls must not overwrite what the user is typing.
  const dirtyRef = useRef(dirty)
  useEffect(() => { dirtyRef.current = dirty })

  const adopt = useCallback((body: WinterResponse, force: boolean) => {
    setServer(body)
    if (force || !dirtyRef.current) {
      setDraft(body.settings)
      setLowText(null)
      setHighText(null)
      setTargetText(null)
    }
  }, [])

  const fetchState = useCallback(async () => {
    try {
      const res = await fetch("/api/winter-precondition", { cache: "no-store" })
      const body = await readBody(res)
      if (!res.ok) { setLoadError(errorText(body, `Couldn't load (${res.status}).`)); return }
      setLoadError(null)
      adopt(body as unknown as WinterResponse, false)
    } catch {
      setLoadError("Couldn't reach the Pi.")
    }
  }, [adopt])

  useEffect(() => {
    const first = window.setTimeout(() => void fetchState(), 0)
    // Poll only while the page is on screen; catch up as soon as it is again.
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") void fetchState()
    }, POLL_MS)
    const onVisible = () => { if (document.visibilityState === "visible") void fetchState() }
    document.addEventListener("visibilitychange", onVisible)
    return () => {
      window.clearTimeout(first)
      window.clearInterval(timer)
      document.removeEventListener("visibilitychange", onVisible)
    }
  }, [fetchState])

  function revert() {
    if (!saved) return
    setDraft(saved)
    setLowText(null)
    setHighText(null)
    setTargetText(null)
    setPass("")
    setClearPass(false)
    setSaveError(null)
  }

  async function submit() {
    if (!saved) return
    const invalid = lowF == null ? "Enter a temperature to heat below."
      : highF == null ? "Enter a temperature to stop at."
      : targetF == null ? "Enter a temperature to warm to."
      : validateWinter(merged)
    if (invalid) { setSaveError(invalid); return }
    const body: Record<string, unknown> = { ...changes }
    if (pass !== "") body.mqttPass = pass
    else if (clearPass) body.mqttPass = ""
    setSaving(true)
    setSaveError(null)
    try {
      const res = await fetch("/api/winter-precondition", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      })
      const reply = await readBody(res)
      if (!res.ok) { setSaveError(errorText(reply, `Couldn't save (${res.status}).`)); return }
      setPass("")
      setClearPass(false)
      adopt(reply as unknown as WinterResponse, true)
    } catch {
      setSaveError("Couldn't reach the Pi. Try again.")
    } finally {
      setSaving(false)
    }
  }

  const set = (patch: Partial<WinterSettings>) => { setDraft(d => ({ ...d, ...patch })); setSaveError(null) }
  const unit = tempF ? "°F" : "°C"
  const status = server?.status

  return (
    <section className="glass-card space-y-4 p-4">
      <div>
        <h2 className="flex items-center gap-2 text-sm font-semibold text-slate-200">
          <LocalFireDepartmentIcon className="h-4 w-4 text-orange-400" /> Winter battery warm-up
        </h2>
        <p className="t-xs mt-1">
          Keeps the battery warm on cold days so the car is ready when you get in. Only runs while the car is plugged in
          and in Park, and only starts inside your time window.
        </p>
        <p className="t-xs mt-1">Heating always stops if the car is unplugged or shifted out of Park.</p>
        <p className="t-xs mt-1">
          Sentry Mate sends the battery temperature. The Pi never wakes the car to read it; with no fresh reading it waits.
        </p>
      </div>

      {loadError && !server && <p className="text-sm text-red-300" role="alert">{loadError}</p>}

      {server && (
        <>
          <Toggle label="Warm the battery" checked={draft.enabled} onChange={enabled => set({ enabled })} disabled={saving} />

          <Field label="Mode">
            <SegPicker<WinterMode>
              value={draft.mode}
              disabled={saving}
              onChange={mode => {
                set({ mode })
                // The other mode's fields go off screen: drop what was typed
                // there, so Save never fails on a field that isn't shown.
                if (mode === "once") { setLowText(null); setHighText(null) } else setTargetText(null)
              }}
              options={[
                { value: "range", label: "Keep in range" },
                { value: "once", label: "Warm once" },
              ]}
            />
            <p className="t-xs mt-1">
              {draft.mode === "once"
                ? `Warm once: when the window starts, heats until the battery is at least ${targetF == null ? "the target" : formatTempF(targetF, tempF)}, then stops until the next window.`
                : "Keep in range: heats when the battery drops below the first temperature and stops at the second, as often as needed in the window."}
            </p>
          </Field>

          {draft.mode === "once" ? (
            <Field label={`Warm to (${unit})`}>
              <input type="number" inputMode="numeric" className={inputClass} value={targetText ?? fToInput(draft.targetF, tempF)} disabled={saving}
                aria-label="Warm to" onChange={e => { setTargetText(e.target.value); setSaveError(null) }} />
            </Field>
          ) : (
            <div className="grid gap-3 sm:grid-cols-2">
              <Field label={`Heat when below (${unit})`}>
                <input type="number" inputMode="numeric" className={inputClass} value={lowText ?? fToInput(draft.lowF, tempF)} disabled={saving}
                  aria-label="Heat when below" onChange={e => { setLowText(e.target.value); setSaveError(null) }} />
              </Field>
              <Field label={`Stop at (${unit})`}>
                <input type="number" inputMode="numeric" className={inputClass} value={highText ?? fToInput(draft.highF, tempF)} disabled={saving}
                  aria-label="Stop at" onChange={e => { setHighText(e.target.value); setSaveError(null) }} />
              </Field>
            </div>
          )}

          <Field label="How to heat">
            <SegPicker<WinterMethod>
              value={draft.method}
              disabled={saving}
              onChange={method => set({ method })}
              options={[
                { value: "manual", label: "Manual battery preconditioning (recommended)" },
                { value: "climate", label: "Climate" },
                { value: "max", label: "Max (Defrost)" },
              ]}
            />
            <p className="t-xs mt-1">{METHOD_HELP[draft.method] ?? ""}</p>
          </Field>

          <Field label="Time window">
            <div className="flex flex-wrap items-center gap-2">
              <input type="time" className={cn(inputClass, "w-32")} aria-label="Window start" disabled={saving}
                value={Number.isFinite(draft.windowStart) ? minutesToInput(draft.windowStart) : ""}
                onChange={e => set({ windowStart: inputToMinutes(e.target.value) ?? Number.NaN })} />
              <span className="t-sm">to</span>
              <input type="time" className={cn(inputClass, "w-32")} aria-label="Window end" disabled={saving}
                value={Number.isFinite(draft.windowEnd) ? minutesToInput(draft.windowEnd) : ""}
                onChange={e => set({ windowEnd: inputToMinutes(e.target.value) ?? Number.NaN })} />
            </div>
            <div className="mt-2">
              <DayChips value={draft.windowDays} onChange={windowDays => set({ windowDays })} disabled={saving} />
            </div>
            <p className="t-xs mt-1">
              Heating only starts in this window, and stops when it ends. An end before the start runs past midnight; the days are the days it starts. Uses the Pi's clock.
            </p>
          </Field>

          <details className="rounded-lg border border-white/10 bg-white/[0.02]">
            <summary className="flex cursor-pointer list-none items-center justify-between px-3 py-2 text-sm text-slate-200">
              Sentry Mate connection
              <ExpandMoreIcon className="h-4 w-4 text-slate-400" />
            </summary>
            <div className="space-y-3 border-t border-white/5 p-3">
              <Field label="MQTT URL">
                <input type="text" className={inputClass} value={draft.mqttUrl} placeholder="mqtts://broker.local:8883"
                  aria-label="MQTT URL" autoComplete="off" spellCheck={false} disabled={saving}
                  onChange={e => set({ mqttUrl: e.target.value })} />
              </Field>
              <div className="grid gap-3 sm:grid-cols-2">
                <Field label="Username">
                  <input type="text" className={inputClass} value={draft.mqttUser} aria-label="Username"
                    autoComplete="off" disabled={saving} onChange={e => set({ mqttUser: e.target.value })} />
                </Field>
                <Field label="Password">
                  <input type="password" className={inputClass} value={pass} aria-label="Password" autoComplete="new-password"
                    placeholder={draft.mqttPassSet && !clearPass ? "Saved" : ""} disabled={saving}
                    onChange={e => { setPass(e.target.value); setClearPass(false); setSaveError(null) }} />
                  {draft.mqttPassSet && !clearPass && pass === "" && (
                    <button type="button" className="mt-1 text-xs text-blue-400 hover:underline" onClick={() => setClearPass(true)}>
                      Clear
                    </button>
                  )}
                  {clearPass && <p className="t-xs mt-1">The password will be removed when you save.</p>}
                </Field>
              </div>
              <Field label="Topic prefix">
                <input type="text" className={inputClass} value={draft.mqttPrefix} placeholder="sentrymate/<car name>"
                  aria-label="Topic prefix" spellCheck={false} disabled={saving} onChange={e => set({ mqttPrefix: e.target.value })} />
                <p className="t-xs mt-1">
                  Use the topic shown on Sentry Mate's broker page, e.g. sentrymate/&lt;car name&gt; (lowercase; topics are case-sensitive).
                </p>
              </Field>
              <Field label="Certificate pin (optional)">
                <input type="text" className={inputClass} value={draft.mqttPin} placeholder="SHA-256 of the broker's certificate"
                  aria-label="Certificate pin" spellCheck={false} disabled={saving} onChange={e => set({ mqttPin: e.target.value })} />
              </Field>
              <Toggle label="Allow unencrypted MQTT" checked={draft.mqttAllowPlain} disabled={saving}
                onChange={mqttAllowPlain => set({ mqttAllowPlain })}
                sub={draft.mqttAllowPlain ? <span className="text-amber-300">Anyone on the network can read and fake the battery readings.</span> : undefined} />
            </div>
          </details>

          {saveError && <p className="rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">{saveError}</p>}

          <div className="flex justify-end gap-2">
            <button type="button" className={secondaryButton} onClick={revert} disabled={!dirty || saving}>Cancel</button>
            <button type="button" className={primaryButton} onClick={() => void submit()} disabled={!dirty || saving}>
              {saving ? "Saving…" : "Save"}
            </button>
          </div>

          {status && (
            <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 rounded-lg border border-white/5 bg-white/[0.02] p-3 text-sm">
              <dt className="text-slate-500">Status</dt>
              <dd className="text-slate-200">{winterStateText(status, tempF)}</dd>
              <dt className="text-slate-500">Mode</dt>
              <dd className="text-slate-200">
                {winterModeText(status.mode ?? server.settings.mode)}
                {(status.mode ?? server.settings.mode) === "once" &&
                  <span className="text-slate-500"> · to {formatTempF(server.settings.targetF, tempF)}</span>}
              </dd>
              {/* The server only knows "done" for the occurrence it is in. */}
              {(status.mode ?? server.settings.mode) === "once" && status.inWindow && <>
                <dt className="text-slate-500">This window</dt>
                <dd className="text-slate-200">{status.doneForToday ? "Done for today" : "Not done yet"}</dd>
              </>}
              <dt className="text-slate-500">Battery</dt>
              <dd className="text-slate-200">
                {status.packTempMinC == null
                  ? "No reading yet"
                  : <>
                      {formatTempC(status.packTempMinC, tempF)} coldest
                      {status.packTempMaxC != null && <> · {formatTempC(status.packTempMaxC, tempF)} warmest</>}
                      {status.tempAgeSecs != null && <span className="text-slate-500"> · {formatAge(status.tempAgeSecs)}{status.canLive ? "" : " (car asleep)"}</span>}
                    </>}
              </dd>
              <dt className="text-slate-500">Time window</dt>
              <dd className="text-slate-200">
                {winterWindowText(server.settings)}
                {status.inWindow != null && <span className="text-slate-500"> · {status.inWindow ? "now inside" : "now outside"}</span>}
              </dd>
              {status.heating && status.heatingMethod && <>
                <dt className="text-slate-500">Heating with</dt>
                <dd className="text-slate-200">{METHOD_NAMES[status.heatingMethod] ?? status.heatingMethod}</dd>
              </>}
              <dt className="text-slate-500">Plugged in</dt>
              <dd className="text-slate-200">{pluggedInText(status)}</dd>
              {gearText(status) && <>
                <dt className="text-slate-500">Gear</dt>
                <dd className="text-slate-200">{gearText(status)}</dd>
              </>}
              <dt className="text-slate-500">Sentry Mate</dt>
              <dd className="text-slate-200">{mqttStateText(status)}</dd>
              {status.manualPreconStatus && <>
                <dt className="text-slate-500">Battery preconditioning</dt>
                <dd className="text-slate-200">
                  {manualPreconStatusText(status.manualPreconStatus)}
                  {status.manualPreconStatusAt != null && <span className="text-slate-500"> · {formatUnixClock(status.manualPreconStatusAt)}</span>}
                </dd>
              </>}
              {status.lastAction && <>
                <dt className="text-slate-500">Last action</dt>
                <dd className="text-slate-200">
                  {status.lastAction}{status.lastActionAt != null && <span className="text-slate-500"> · {formatUnixClock(status.lastActionAt)}</span>}
                </dd>
              </>}
              {status.lastError && <>
                <dt className="text-slate-500">Last error</dt>
                <dd className="text-red-300">{status.lastError}</dd>
              </>}
            </dl>
          )}

          {saved && <WinterTest savedMethod={saved.method} />}
        </>
      )}
    </section>
  )
}
