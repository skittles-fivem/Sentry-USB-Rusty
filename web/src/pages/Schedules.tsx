import { useCallback, useEffect, useRef, useState, type ReactNode } from "react"
import { Link } from "react-router-dom"
import {
  AddIcon,
  BatteryAndroidFrameBoltIcon,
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
import { useHoldReload } from "@/lib/holdReload"
import { settingsHref } from "@/lib/settings/areas"
import { useUnits } from "@/lib/units"
import { cn } from "@/lib/utils"
import {
  BATTERY_HEAT_CAP_MINUTES,
  DAY_KEYS,
  DAY_LABELS,
  EVERY_DAY,
  WEEK_ORDER,
  batteryHeatLimitText,
  batteryHeatStatusText,
  batteryHeatTimes,
  batteryHeatTone,
  carCopyText,
  lastActionText,
  lastReadText,
  originBadgeText,
  syncChipText,
  syncId,
  unaddressableText,
  winterHeldText,
  winterTestText,
  splitDayTimes,
  startOn,
  validateBatteryHeat,
  WEEKDAYS,
  WEEKENDS,
  WINTER_DEFAULTS,
  chargeTimes,
  dayOn,
  daySummary,
  fToInput,
  formatAge,
  formatCoords,
  formatReadingC,
  formatTempF,
  formatUnixClock,
  formatWhen,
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
  winterSummary,
  winterWindowText,
  type BatteryHeatResponse,
  type BatteryHeatSchedule,
  type CarLocation,
  type ChargeSchedule,
  type DayKey,
  type LastRead,
  type PreconditionSchedule,
  type ScheduleKind,
  type SchedulesResponse,
  carDeletePath,
  carEditFailure,
  carSaveBody,
  carEditNote,
  type WinterMethod,
  type WinterMode,
  type WinterResponse,
  type WinterSettings,
  type SyncView,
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

/** The editor's types: the car's two, and the Pi's battery heat. */
type EditorKind = ScheduleKind | "battery-heat"

type Deleting =
  | { kind: ScheduleKind; schedule: AnySchedule }
  | { kind: "battery-heat"; schedule: BatteryHeatSchedule }

function deleteTitle(d: Deleting): string {
  return d.kind === "battery-heat" ? (d.schedule.name.trim() || "Battery heat") : scheduleTitle(d.kind, d.schedule.name)
}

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
  | { kind: "asleep"; message: string; last: LastRead | null }
  | { kind: "blocked"; message: string }
  | { kind: "error"; message: string; last?: LastRead | null }

/** The copy in a failed answer, if the Pi has ever read the car's lists. */
function lastRead(body: Record<string, unknown>): LastRead | null {
  const last = body.last as LastRead | null | undefined
  return last && Array.isArray(last.charge) && Array.isArray(last.precondition) ? last : null
}

export default function Schedules() {
  const [list, setList] = useState<ListState>({ kind: "loading" })
  const [refreshing, setRefreshing] = useState(false)
  const [editor, setEditor] = useState<EditorTarget | null>(null)
  const [deleting, setDeleting] = useState<Deleting | null>(null)
  const battery = useBatteryHeat()
  const { sync, refresh: refreshSync } = useSync()
  const [busyKey, setBusyKey] = useState<string | null>(null)
  /** Why the last change failed, and the row it was made on. */
  const [actionError, setActionError] = useState<{ key: string; text: string } | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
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
      else if (res.status === 502 && body.asleep === true) setList({ kind: "asleep", message: errorText(body, "The car is asleep."), last: lastRead(body) })
      else if (res.status === 409) setList({ kind: "blocked", message: errorText(body, "The Pi's Bluetooth key isn't ready.") })
      else setList({ kind: "error", message: errorText(body, `Couldn't load schedules (${res.status}).`), last: lastRead(body) })
    } catch {
      if (seq === loadSeq.current) setList({ kind: "error", message: "Couldn't reach the Pi. Try again." })
    } finally {
      if (seq === loadSeq.current) setRefreshing(false)
      // A car read is recorded in the store: show its versions and origins.
      void refreshSync()
    }
  }, [refreshSync])

  useEffect(() => {
    const first = setTimeout(() => void load(false), 0)
    return () => clearTimeout(first)
  }, [load])

  // The list version the page was loaded with: the Pi refuses a car change
  // when the schedule changed since (v1.3, Q106).
  const listVer = list.kind === "ready" ? list.data.sync?.ver ?? null : null

  async function save(kind: ScheduleKind, schedule: AnySchedule): Promise<string | null> {
    try {
      const res = await fetch(`/api/schedules/${kind}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: carSaveBody(schedule, listVer),
      })
      const body = await readBody(res)
      if (!res.ok || body.ok === false) {
        const failure = carEditFailure(res.status, body)
        if (failure.reload) void load(false)
        return failure.message
      }
      if (body.readBack === false) setNotice("Sent; not read back yet. The Pi checks it at the next read of the car.")
      return null
    } catch {
      return "Couldn't reach the Pi. Try again."
    }
  }

  async function toggleEnabled(kind: ScheduleKind, schedule: AnySchedule) {
    const key = `${kind}-${schedule.id}`
    setBusyKey(key)
    setActionError(null)
    setNotice(null)
    const failure = await save(kind, { ...schedule, enabled: !schedule.enabled })
    setBusyKey(null)
    if (failure) setActionError({ key, text: failure })
    void load(false)
  }

  async function confirmDelete() {
    if (!deleting) return
    const { kind, schedule } = deleting
    const key = `${kind}-${schedule.id}`
    setBusyKey(key)
    setActionError(null)
    const path = kind === "battery-heat" ? `/api/battery-heat/${schedule.id}` : carDeletePath(kind, schedule.id, listVer)
    try {
      const res = await fetch(path, { method: "DELETE" })
      const body = await readBody(res)
      if (!res.ok || body.ok === false) {
        setActionError({ key, text: kind === "battery-heat"
          ? errorText(body, `Couldn't delete the schedule (${res.status}).`)
          : carEditFailure(res.status, body, "delete").message })
      }
      else if (kind === "battery-heat") battery.adopt(body as unknown as BatteryHeatResponse)
      else if (body.readBack === false) setNotice("Sent; not read back yet. The Pi checks it at the next read of the car.")
    } catch {
      setActionError({ key, text: "Couldn't reach the Pi. Try again." })
    }
    setBusyKey(null)
    setDeleting(null)
    if (kind === "battery-heat") { void battery.reload(); void refreshSync() }
    else void load(false)
  }

  /** A battery heat change: POST/DELETE to the Pi, then show what it says. */
  async function batteryAction(key: string, path: string, init: RequestInit) {
    setBusyKey(key)
    setActionError(null)
    try {
      const res = await fetch(path, init)
      const body = await readBody(res)
      if (!res.ok || body.ok === false) setActionError({ key, text: errorText(body, `That didn't work (${res.status}).`) })
      else battery.adopt(body as unknown as BatteryHeatResponse)
    } catch {
      setActionError({ key, text: "Couldn't reach the Pi. Try again." })
    }
    setBusyKey(null)
    void refreshSync()
  }

  const saveBattery = async (schedule: BatteryHeatSchedule): Promise<string | null> => {
    try {
      const res = await fetch("/api/battery-heat", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(schedule),
      })
      const body = await readBody(res)
      if (!res.ok || body.ok === false) return errorText(body, `Couldn't save the schedule (${res.status}).`)
      battery.adopt(body as unknown as BatteryHeatResponse)
      void refreshSync()
      return null
    } catch {
      return "Couldn't reach the Pi. Try again."
    }
  }

  const data = list.kind === "ready" ? list.data : null
  const last = list.kind === "asleep" || list.kind === "error" ? list.last ?? null : null
  // The lists on screen: live, or the last copy, which can only be looked at.
  const shown = data ?? last
  const readOnly = data == null
  // An error shows on its row; one whose row is gone (its list could not be read again) shows here.
  const rowKeys = new Set([
    ...(shown?.charge ?? []).map(s => `charge-${s.id}`),
    ...(shown?.precondition ?? []).map(s => `precondition-${s.id}`),
    ...(battery.state.kind === "ready" ? battery.state.data.items : []).map(i => `battery-heat-${i.schedule.id}`),
  ])
  const errorOn = (key: string) => actionError?.key === key ? actionError.text : null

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

      <SyncChip sync={sync} />

      {list.kind === "loading" && (
        <div className="glass-card flex items-center gap-2 p-4 text-sm text-slate-400">
          <ProgressActivityIcon className="h-4 w-4 animate-spin" /> Loading schedules…
        </div>
      )}
      {list.kind === "asleep" && (
        <div className="glass-card flex flex-col gap-3 p-4 sm:flex-row sm:items-center sm:justify-between">
          <div>
            <div className="t-md">{last ? `${lastReadText(last)}. The car is asleep.` : "The car is asleep."}</div>
            <div className="t-xs mt-0.5">
              {last ? "These are the car's schedules from then. A change needs the car awake." : "Waking it lets the Pi read its schedules."}
            </div>
          </div>
          <button type="button" className={primaryButton} disabled={refreshing} onClick={() => void load(true)}>
            {refreshing ? "Waking…" : last ? "Wake the car to edit" : "Wake and load"}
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
        <div className="glass-card p-4 text-sm text-red-300" role="alert">
          {list.message}
          {last && <div className="t-xs mt-1 text-slate-400">{lastReadText(last)}: the car's schedules from then are below. Refresh to change them.</div>}
        </div>
      )}
      {last != null && last.leftOut > 0 && (
        <p className="t-xs text-amber-300">
          {last.leftOut === 1 ? "1 schedule isn't" : `${last.leftOut} schedules aren't`} in this copy. Load the live list to see {last.leftOut === 1 ? "it" : "them"}.
        </p>
      )}

      {notice && (
        <div className="rounded-lg border border-sky-500/20 bg-sky-500/10 px-3 py-2 text-sm text-sky-300" role="status">
          {notice}
        </div>
      )}

      {actionError && !rowKeys.has(actionError.key) && (
        <div className="rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">
          {actionError.text}
        </div>
      )}

      {shown && (
        <>
          <ScheduleSection
            title="Charge schedules"
            icon={<EvStationIcon className="h-4 w-4 text-emerald-400" />}
            count={shown.charge.length}
            max={data?.maxCharge ?? null}
            empty="No charge schedules."
          >
            {shown.charge.map(s => (
              <ScheduleRow key={`charge-${s.id}`} kind="charge" schedule={s} times={chargeTimes(s)} sync={sync}
                busy={busyKey === `charge-${s.id}`} error={errorOn(`charge-${s.id}`)} readOnly={readOnly}
                onToggle={() => void toggleEnabled("charge", s)}
                onEdit={() => setEditor({ kind: "charge", schedule: s })}
                onDelete={() => setDeleting({ kind: "charge", schedule: s })} />
            ))}
          </ScheduleSection>
          <ScheduleSection
            title="Precondition schedules"
            icon={<DeviceThermostatIcon className="h-4 w-4 text-sky-400" />}
            count={shown.precondition.length}
            max={data?.maxPrecondition ?? null}
            empty="No precondition schedules."
          >
            {shown.precondition.map(s => (
              <ScheduleRow key={`precondition-${s.id}`} kind="precondition" schedule={s} times={preconditionTimes(s)} sync={sync}
                busy={busyKey === `precondition-${s.id}`} error={errorOn(`precondition-${s.id}`)} readOnly={readOnly}
                onToggle={() => void toggleEnabled("precondition", s)}
                onEdit={() => setEditor({ kind: "precondition", schedule: s })}
                onDelete={() => setDeleting({ kind: "precondition", schedule: s })} />
            ))}
          </ScheduleSection>
        </>
      )}

      <BatteryHeatSection
        state={battery.state}
        sync={sync}
        busyKey={busyKey}
        errorOn={errorOn}
        onToggle={s => void batteryAction(`battery-heat-${s.id}`, "/api/battery-heat", {
          method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...s, enabled: !s.enabled }),
        })}
        onEdit={s => setEditor({ kind: "battery-heat", schedule: s })}
        onDelete={s => setDeleting({ kind: "battery-heat", schedule: s })}
        onRun={s => void batteryAction(`battery-heat-${s.id}`, `/api/battery-heat/${s.id}/run`, { method: "POST" })}
        onStop={s => void batteryAction(`battery-heat-${s.id}`, `/api/battery-heat/${s.id}/stop`, { method: "POST" })}
        onSeen={id => void batteryAction(`battery-heat-${id}`, `/api/battery-heat/${id}/seen`, { method: "POST" })}
        onAdd={() => setEditor({ kind: "battery-heat-new", schedule: null })}
      />

      {(data || battery.state.kind === "ready") && (
        <div>
          <button type="button" className={cn(primaryButton, "inline-flex items-center gap-1.5")}
            // The car's list can't be changed now: battery heat is what can be added.
            onClick={() => setEditor({ kind: data === null && battery.state.kind === "ready" && list.kind !== "loading" ? "battery-heat-new" : null, schedule: null })}>
            <AddIcon className="h-4 w-4" /> Add schedule
          </button>
        </div>
      )}

      <WinterCard sync={sync} onChanged={() => void refreshSync()} />

      {editor && (
        <ScheduleEditor
          target={editor}
          data={data}
          carLoading={list.kind === "loading"}
          asleep={list.kind === "asleep"}
          reading={refreshing}
          onWake={list.kind === "asleep" || list.kind === "error" ? () => void load(true) : undefined}
          battery={battery.state.kind === "ready" ? battery.state.data : null}
          onClose={() => setEditor(null)}
          onSave={save}
          onSaveBattery={saveBattery}
          onSaved={kind => { setEditor(null); if (kind === "battery-heat") void battery.reload(); else void load(false) }}
        />
      )}

      {deleting && (
        <Modal title="Delete schedule?" size="sm" onClose={() => setDeleting(null)} dismissable={busyKey === null}
          footer={
            <div className="flex justify-end gap-2">
              <button type="button" className={secondaryButton} disabled={busyKey !== null} onClick={() => setDeleting(null)}>Cancel</button>
              <button type="button" disabled={busyKey !== null}
                className="rounded-lg bg-red-500 px-4 py-2 text-sm font-medium text-white hover:bg-red-400 disabled:opacity-40"
                onClick={() => void confirmDelete()}>
                {busyKey !== null ? "Deleting…" : "Delete"}
              </button>
            </div>
          }>
          <p className="t-sm">
            “{deleteTitle(deleting)}” will be removed from {deleting.kind === "battery-heat" ? "this Pi" : "the car"}.
          </p>
        </Modal>
      )}
    </div>
  )
}

/** The schedule store's sync state: who changed what, and what Sentry Mate
 *  was sent. `now` is the browser's clock when it was read, for "ago" texts. */
interface SyncState {
  view: SyncView | null
  now: number
}

function useSync() {
  const [state, setState] = useState<SyncState>({ view: null, now: 0 })
  const seq = useRef(0)

  const refresh = useCallback(async () => {
    const mine = ++seq.current
    try {
      const res = await fetch("/api/carlink/sched", { cache: "no-store" })
      const body = await readBody(res)
      if (mine !== seq.current) return
      // Not running (an older Pi, or control failed): no chip, no badges.
      setState({ view: res.ok && typeof body.ver === "number" ? body as unknown as SyncView : null, now: Date.now() })
    } catch {
      if (mine === seq.current) setState({ view: null, now: Date.now() })
    }
  }, [])

  useEffect(() => {
    const first = window.setTimeout(() => void refresh(), 0)
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") void refresh()
    }, POLL_MS)
    return () => {
      window.clearTimeout(first)
      window.clearInterval(timer)
    }
  }, [refresh])

  return { sync: state, refresh }
}

/** "Shared with Sentry Mate · list v412 · sent 12 s ago", hidden when not paired. */
function SyncChip({ sync }: { sync: SyncState }) {
  const chip = syncChipText(sync.view, sync.now)
  if (!chip) return null
  const copy = carCopyText(sync.view)
  const hidden = unaddressableText(sync.view)
  return (
    <div className="flex flex-col gap-1" data-testid="sync-chip">
      <span className={cn("inline-flex w-fit items-center rounded-full border px-2.5 py-1 text-xs",
        chip.tone === "ok" ? "border-emerald-500/20 bg-emerald-500/10 text-emerald-300"
          : chip.tone === "warn" ? "border-amber-500/20 bg-amber-500/10 text-amber-300"
            : "border-white/10 bg-white/5 text-slate-400")}>
        {chip.text}
      </span>
      {copy && <span className="t-xs">{copy}</span>}
      {hidden && <span className="t-xs text-amber-300">{hidden}</span>}
    </div>
  )
}

/** Who changed a row last ("Set from Sentry Mate · 2 min ago"). */
function OriginBadge({ sync, id }: { sync: SyncState; id: string }) {
  const text = originBadgeText(sync.view, id, sync.now)
  if (!text) return null
  const fromSm = sync.view?.items[id]?.origin === "sm" && sync.view.unconfirmed !== id
  return <div className={cn("t-xs mt-0.5", fromSm ? "text-sky-300" : "text-slate-500")}>{text}</div>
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

/** Under a row's name: that its change is on the way, or why it failed. */
function RowState({ busy, error }: { busy: string | null; error: string | null }) {
  if (busy) return <div className="t-xs mt-0.5 flex items-center gap-1.5 text-sky-300" role="status"><ProgressActivityIcon className="h-3 w-3 animate-spin" />{busy}</div>
  return error ? <div className="t-xs mt-0.5 text-red-300" role="alert">{error}</div> : null
}

function ScheduleRow({ kind, schedule, times, sync, busy, error, readOnly, onToggle, onEdit, onDelete }: {
  kind: ScheduleKind
  schedule: AnySchedule
  times: string
  sync: SyncState
  busy: boolean
  error: string | null
  /** From the last copy: shown, not changed. */
  readOnly: boolean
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
        <OriginBadge sync={sync} id={syncId(kind, schedule.id)} />
        <RowState busy={busy ? "Sending to the car…" : null} error={error} />
      </div>
      <input type="checkbox" className="toggle-switch disabled:opacity-50" checked={schedule.enabled} disabled={busy || readOnly}
        aria-label={`${title} enabled`} onChange={onToggle} />
      <button type="button" className={iconButton} aria-label={`Edit ${title}`} onClick={onEdit} disabled={busy || readOnly}>
        <EditIcon className="h-4 w-4" />
      </button>
      <button type="button" className={iconButton} aria-label={`Delete ${title}`} onClick={onDelete} disabled={busy || readOnly}>
        <DeleteIcon className="h-4 w-4" />
      </button>
    </li>
  )
}

// ─── Add / edit ──────────────────────────────────────────────────────────────

type EditorTarget =
  | { kind: null; schedule: null }
  /** Adding, with Battery heat picked. */
  | { kind: "battery-heat-new"; schedule: null }
  | { kind: "charge"; schedule: ChargeSchedule }
  | { kind: "precondition"; schedule: PreconditionSchedule }
  | { kind: "battery-heat"; schedule: BatteryHeatSchedule }

interface Draft {
  kind: EditorKind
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
  // Battery heat: one time for every day, or one per selected day.
  sameTime: boolean
  dayTimes: Record<DayKey, string>
  // Typed text; "" means not set. Temperatures in the user's unit.
  maxMinutes: string
  targetText: string
  belowText: string
}

function sameDayTimes(time: string): Record<DayKey, string> {
  return Object.fromEntries(DAY_KEYS.map(k => [k, time])) as Record<DayKey, string>
}

function initialDraft(target: EditorTarget, car: CarLocation | null, useF: boolean): Draft {
  const base: Draft = {
    kind: target.kind === "battery-heat-new" ? "battery-heat" : "charge", name: "", days: EVERY_DAY, oneTime: false, enabled: true,
    startEnabled: true, start: "23:00", endEnabled: false, end: "06:00", readyBy: "07:30",
    latitude: car ? String(car.latitude) : "", longitude: car ? String(car.longitude) : "",
    where: car ? "car" : "manual",
    sameTime: true, dayTimes: sameDayTimes("06:00"), maxMinutes: "30", targetText: "", belowText: "",
  }
  if (target.kind === "battery-heat-new") return { ...base, start: "06:00" }
  if (target.kind === "battery-heat") {
    const b = target.schedule
    const dayTimes = Object.fromEntries(DAY_KEYS.map((k, d) => [k, minutesToInput(startOn(b, d))])) as Record<DayKey, string>
    const sameTime = b.oneTime || WEEK_ORDER.filter(d => dayOn(b.daysOfWeek, d)).every(d => startOn(b, d) === b.startTime)
    return {
      ...base, kind: "battery-heat", name: b.name, days: b.daysOfWeek, oneTime: b.oneTime, enabled: b.enabled,
      start: minutesToInput(b.startTime), sameTime, dayTimes,
      maxMinutes: b.maxMinutes == null ? "" : String(b.maxMinutes),
      targetText: b.targetF == null ? "" : fToInput(b.targetF, useF),
      belowText: b.startBelowF == null ? "" : fToInput(b.startBelowF, useF),
    }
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

/** A typed temperature, or null when empty; NaN when it isn't a number. */
function optionalF(text: string, useF: boolean): number | null {
  if (text.trim() === "") return null
  return inputToF(text, useF) ?? Number.NaN
}

function draftToBatteryHeat(draft: Draft, id: number, useF: boolean): BatteryHeatSchedule {
  // One time: the next start at this time, on any day. The picked days are
  // still sent, so switching back to Weekly later brings them back.
  const days = (draft.days & EVERY_DAY) || (draft.oneTime ? EVERY_DAY : 0)
  const single = { startTime: inputToMinutes(draft.start) ?? -1, times: {} }
  const split = () => {
    const perDay: Partial<Record<DayKey, number>> = {}
    for (const k of DAY_KEYS) perDay[k] = inputToMinutes(draft.dayTimes[k]) ?? -1
    return splitDayTimes(days, perDay)
  }
  const { startTime, times } = draft.oneTime || draft.sameTime ? single : split()
  const max = draft.maxMinutes.trim()
  return {
    id, name: draft.name.trim(), enabled: draft.enabled, daysOfWeek: days, oneTime: draft.oneTime,
    startTime, times,
    maxMinutes: max === "" ? null : Number(max),
    targetF: optionalF(draft.targetText, useF),
    startBelowF: optionalF(draft.belowText, useF),
  }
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

function ScheduleEditor({ target, data, carLoading, asleep, reading, onWake, battery, onClose, onSave, onSaveBattery, onSaved }: {
  target: EditorTarget
  /** The car's schedules, when they could be read. */
  data: SchedulesResponse | null
  /** The car's schedules are still being read. */
  carLoading: boolean
  /** They could not be read because the car sleeps. */
  asleep: boolean
  /** A read is under way. */
  reading: boolean
  /** Wakes the car and reads them; absent when waking would not help. */
  onWake?: () => void
  battery: BatteryHeatResponse | null
  onClose: () => void
  onSave: (kind: ScheduleKind, schedule: AnySchedule) => Promise<string | null>
  onSaveBattery: (schedule: BatteryHeatSchedule) => Promise<string | null>
  onSaved: (kind: EditorKind) => void
}) {
  const { tempF } = useUnits()
  const car = data?.carLocation ?? null
  const [draft, setDraft] = useState<Draft>(() => initialDraft(target, car, tempF))
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const adding = target.schedule === null
  const update = (patch: Partial<Draft>) => { setDraft(d => ({ ...d, ...patch })); setError(null) }
  // Opened while the car's schedules were still loading: once they arrive,
  // a new schedule's location is the car's, unless one was typed meanwhile.
  const [seenCar, setSeenCar] = useState(car)
  if (car !== seenCar) {
    setSeenCar(car)
    if (car && draft.where === "manual" && draft.latitude.trim() === "" && draft.longitude.trim() === "")
      setDraft({ ...draft, where: "car", latitude: String(car.latitude), longitude: String(car.longitude) })
  }
  const isBattery = draft.kind === "battery-heat"
  const unit = tempF ? "°F" : "°C"
  const sentryMate = battery?.sentryMateConfigured ?? false

  const count = draft.kind === "charge" ? data?.charge.length ?? 0
    : draft.kind === "precondition" ? data?.precondition.length ?? 0
    : battery?.items.length ?? 0
  const max = draft.kind === "charge" ? data?.maxCharge ?? null
    : draft.kind === "precondition" ? data?.maxPrecondition ?? null
    : battery?.maxSchedules ?? null
  const full = adding && max != null && count >= max
  // The car's schedules couldn't be read (asleep, Bluetooth): only battery heat can be added.
  const carUnavailable = !isBattery && data === null

  async function submit() {
    if (draft.kind === "battery-heat") {
      const schedule = draftToBatteryHeat(draft, target.schedule?.id ?? 0, tempF)
      if (!draft.oneTime && !draft.sameTime && WEEK_ORDER.some(d => dayOn(schedule.daysOfWeek, d) && inputToMinutes(draft.dayTimes[DAY_KEYS[d]]) == null)) {
        setError("Enter a start time for each day.")
        return
      }
      if (draft.maxMinutes.trim() !== "" && !/^\d+$/.test(draft.maxMinutes.trim())) { setError("Heat for up to must be whole minutes."); return }
      const invalid = validateBatteryHeat(schedule, sentryMate, tempF)
      if (invalid) { setError(invalid); return }
      setSaving(true)
      const failure = await onSaveBattery(schedule)
      setSaving(false)
      if (failure) setError(failure)
      else onSaved("battery-heat")
      return
    }
    const schedule = draftToSchedule(draft, target.schedule?.id ?? 0)
    const invalid = draft.kind === "charge"
      ? validateCharge(schedule as ChargeSchedule)
      : validatePrecondition(schedule as PreconditionSchedule)
    if (invalid) { setError(invalid); return }
    setSaving(true)
    const failure = await onSave(draft.kind, schedule)
    setSaving(false)
    if (failure) setError(failure)
    else onSaved(draft.kind)
  }

  return (
    <Modal title={adding ? "Add schedule" : "Edit schedule"} onClose={onClose} dismissable={!saving}
      footer={
        <div className="flex items-center justify-end gap-2">
          <button type="button" className={secondaryButton} onClick={onClose} disabled={saving}>Cancel</button>
          <button type="button" className={primaryButton} onClick={() => void submit()} disabled={saving || full || carUnavailable}>
            {saving ? "Saving…" : "Save"}
          </button>
        </div>
      }>
      <div className="space-y-4">
        {adding && (
          <Field label="Type">
            <SegPicker<EditorKind>
              value={draft.kind}
              onChange={kind => update({ kind, ...(kind === "battery-heat" && draft.kind !== "battery-heat" ? { start: "06:00" } : {}) })}
              options={[
                { value: "charge", label: "Charge" },
                { value: "precondition", label: "Precondition" },
                { value: "battery-heat", label: "Battery heat (Pi)" },
              ]}
            />
            {full && <p className="t-xs mt-1 text-amber-300">
              {isBattery ? `There are already ${max} battery heat schedules.` : `The car already has ${max} of these.`} Delete one first.
            </p>}
            {carUnavailable && (carLoading
              ? <p className="t-xs mt-1 text-slate-400">Loading the car's schedules…</p>
              : (
                <div className="mt-2 flex flex-wrap items-center gap-2">
                  <p className="t-xs min-w-0 flex-1 basis-48 text-amber-300">
                    {asleep ? "The car is asleep. Its schedules" : "The car's schedules couldn't be read. They"} have to be loaded before one can be added.
                    {onWake && " What you typed stays."}
                  </p>
                  {onWake && (
                    <button type="button" className={secondaryButton} disabled={reading} onClick={onWake}>
                      {reading && <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" />}
                      {reading ? "Waking the car…" : "Wake the car and load"}
                    </button>
                  )}
                </div>
              ))}
          </Field>
        )}

        {!isBattery && (
          <p className="t-xs text-slate-400" data-testid="car-edit-note">
            {carEditNote(data?.sync)}
          </p>
        )}

        {isBattery && (
          <p className="t-xs">
            Heats only the battery using Tesla's battery preconditioning. Run by this Pi, not stored in the car. Only while
            plugged in; stops if unplugged or shifted out of Park.
          </p>
        )}

        <Field label="Name">
          <input type="text" className={inputClass} value={draft.name} maxLength={40}
            placeholder={draft.kind === "charge" ? "Charge" : draft.kind === "precondition" ? "Precondition" : "Battery heat"}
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

        {isBattery ? (
          <BatteryHeatFields draft={draft} update={update} unit={unit} sentryMate={sentryMate} />
        ) : draft.kind === "charge" ? (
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
        {!isBattery && <p className="t-xs -mt-2">Times are the car's local time.</p>}

        {!isBattery && <Field label="Location">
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
        </Field>}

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
      <div className="grid max-w-md grid-cols-7 gap-1">
        {DAY_LABELS.map((label, day) => {
          const on = dayOn(value, day)
          return (
            <button key={label} type="button" aria-pressed={on} disabled={disabled}
              onClick={() => onChange(toggleDay(value, day))}
              className={cn(
                "min-w-0 rounded-lg border px-1 py-1.5 text-xs font-medium transition-colors disabled:opacity-50",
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

// ─── Battery heat ────────────────────────────────────────────────────────────

function BatteryHeatFields({ draft, update, unit, sentryMate }: {
  draft: Draft
  update: (patch: Partial<Draft>) => void
  unit: string
  sentryMate: boolean
}) {
  const selected = WEEK_ORDER.filter(d => dayOn(draft.days, d))
  const single = draft.oneTime || draft.sameTime
  const temps = draft.targetText.trim() !== "" || draft.belowText.trim() !== ""
  return (
    <div className="space-y-3">
      {!draft.oneTime && (
        <Toggle label="Same time every day" checked={draft.sameTime}
          onChange={sameTime => update(sameTime
            // Back to one time: the first selected day's.
            ? { sameTime, start: selected.length ? draft.dayTimes[DAY_KEYS[selected[0]]] : draft.start }
            : { sameTime, dayTimes: sameDayTimes(draft.start) })} />
      )}
      {single ? (
        <Field label="Start time">
          <input type="time" className={cn(inputClass, "w-auto")} value={draft.start} aria-label="Start time"
            onChange={e => update({ start: e.target.value })} />
        </Field>
      ) : (
        <Field label="Start times">
          {selected.length === 0 ? <p className="t-xs">Pick days above.</p> : (
            <div className="grid gap-2 sm:grid-cols-2">
              {selected.map(d => (
                <label key={d} className="flex items-center gap-2">
                  <span className="t-sm w-10">{DAY_LABELS[d]}</span>
                  <input type="time" className={cn(inputClass, "w-auto")} aria-label={`${DAY_LABELS[d]} start time`}
                    value={draft.dayTimes[DAY_KEYS[d]]}
                    onChange={e => update({ dayTimes: { ...draft.dayTimes, [DAY_KEYS[d]]: e.target.value } })} />
                </label>
              ))}
            </div>
          )}
        </Field>
      )}
      <p className="t-xs -mt-1">Times use the Pi's clock.</p>

      <Field label="Heat for up to (minutes)">
        <input type="number" inputMode="numeric" min={5} max={BATTERY_HEAT_CAP_MINUTES} className={cn(inputClass, "w-48")}
          placeholder="Until the car finishes" aria-label="Heat for up to" value={draft.maxMinutes}
          onChange={e => update({ maxMinutes: e.target.value })} />
        <p className="t-xs mt-1">
          5 to {BATTERY_HEAT_CAP_MINUTES} minutes. Leave it empty to let the car finish by itself; the Pi then stops it after
          2 hours at the latest.
        </p>
      </Field>

      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={`Start only below (${unit})`}>
          <input type="number" inputMode="numeric" className={inputClass} placeholder="Any temperature" aria-label="Start only below"
            value={draft.belowText} onChange={e => update({ belowText: e.target.value })} />
        </Field>
        <Field label={`Stop at battery temperature (${unit})`}>
          <input type="number" inputMode="numeric" className={inputClass} placeholder="Optional" aria-label="Stop at battery temperature"
            value={draft.targetText} onChange={e => update({ targetText: e.target.value })} />
        </Field>
      </div>
      <p className={cn("t-xs", temps && !sentryMate && "text-amber-300")}>
        Battery temperatures come from Sentry Mate, configured in Winter battery warm-up
        {sentryMate ? "" : " (not set up yet)"}. Start only below heats only when a live reading shows the battery is colder
        (already warm: skipped that day). The Pi never wakes the car just to read it.
      </p>
    </div>
  )
}

type BatteryListState =
  | { kind: "loading" }
  | { kind: "ready"; data: BatteryHeatResponse }
  | { kind: "error"; message: string }

/** The Pi's battery heat schedules, polled while the page is on screen. */
function useBatteryHeat() {
  const [state, setState] = useState<BatteryListState>({ kind: "loading" })
  // Only the newest answer may write the list.
  const seq = useRef(0)

  const adopt = useCallback((data: BatteryHeatResponse) => {
    if (!Array.isArray(data.items)) return
    seq.current++
    setState({ kind: "ready", data })
  }, [])

  const reload = useCallback(async () => {
    const mine = ++seq.current
    const failed = (message: string) => setState(s => s.kind === "ready" ? s : { kind: "error", message })
    try {
      const res = await fetch("/api/battery-heat", { cache: "no-store" })
      const body = await readBody(res)
      if (mine !== seq.current) return
      if (!res.ok || !Array.isArray(body.items)) { failed(errorText(body, `Couldn't load battery heat schedules (${res.status}).`)); return }
      setState({ kind: "ready", data: body as unknown as BatteryHeatResponse })
    } catch {
      if (mine === seq.current) failed("Couldn't reach the Pi.")
    }
  }, [])

  useEffect(() => {
    const first = window.setTimeout(() => void reload(), 0)
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") void reload()
    }, POLL_MS)
    const onVisible = () => { if (document.visibilityState === "visible") void reload() }
    document.addEventListener("visibilitychange", onVisible)
    return () => {
      window.clearTimeout(first)
      window.clearInterval(timer)
      document.removeEventListener("visibilitychange", onVisible)
    }
  }, [reload])

  return { state, reload, adopt }
}

function BatteryHeatSection({ state, sync, busyKey, errorOn, onToggle, onEdit, onDelete, onRun, onStop, onSeen, onAdd }: {
  state: BatteryListState
  sync: SyncState
  busyKey: string | null
  /** Why the last change of this row failed. */
  errorOn: (key: string) => string | null
  onToggle: (s: BatteryHeatSchedule) => void
  onEdit: (s: BatteryHeatSchedule) => void
  onDelete: (s: BatteryHeatSchedule) => void
  onRun: (s: BatteryHeatSchedule) => void
  onStop: (s: BatteryHeatSchedule) => void
  onSeen: (id: number) => void
  onAdd: () => void
}) {
  const { tempF } = useUnits()
  const data = state.kind === "ready" ? state.data : null
  return (
    <section className="glass-card p-4">
      <div className="mb-1 flex items-center justify-between gap-2">
        <h2 className="flex items-center gap-2 text-sm font-semibold text-slate-200">
          <BatteryAndroidFrameBoltIcon className="h-4 w-4 text-orange-400" />Battery heat schedules
        </h2>
        {data && <span className="t-xs">{data.items.length} of {data.maxSchedules}</span>}
      </div>
      <p className="t-xs mb-3">
        Heats only the battery at set times, using Tesla's battery preconditioning. Run by this Pi, not stored in the car.
      </p>
      {state.kind === "loading" && <p className="t-sm text-slate-500">Loading…</p>}
      {state.kind === "error" && <p className="t-sm text-red-300" role="alert">{state.message}</p>}
      {data?.stopping?.map(({ id, name }) => (
        <div key={id} className="mb-3 rounded-lg border border-amber-500/20 bg-amber-500/10 px-3 py-2 text-sm text-amber-300" role="status">
          “{name.trim() || "Battery heat"}” was deleted. The Pi is still trying to stop its heating.
        </div>
      ))}
      {data?.stopFailed?.map(({ id, name, at }) => {
        const title = name.trim() || "Battery heat"
        return (
          <div key={id} className="mb-3 flex items-center justify-between gap-3 rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">
            <span>“{title}” was deleted, but the Pi could not confirm that its heating stopped ({formatWhen(at)}). Check the car.</span>
            <button type="button" className={secondaryButton} disabled={busyKey === `battery-heat-${id}`} onClick={() => onSeen(id)}
              aria-label={`Dismiss the message about ${title}`}>
              OK
            </button>
          </div>
        )
      })}
      {data && data.items.length === 0 && (
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="t-sm text-slate-500">No battery heat schedules.</p>
          <button type="button" className={secondaryButton} onClick={onAdd}>
            <AddIcon className="h-4 w-4" /> Add battery heat
          </button>
        </div>
      )}
      {data && data.items.length > 0 && (
        <ul className="divide-y divide-white/5">
          {data.items.map(({ schedule: s, status, needsFixing, overLimit }) => {
            const title = s.name.trim() || "Battery heat"
            const busy = busyKey === `battery-heat-${s.id}`
            const running = status.state === "heating" || status.state === "waiting" || (status.state === "error" && status.at == null)
            const temps = [
              s.startBelowF != null ? `below ${formatTempF(s.startBelowF, tempF)}` : null,
              s.targetF != null ? `stop at ${formatTempF(s.targetF, tempF)}` : null,
            ].filter(Boolean).join(" · ")
            const next = !running && s.enabled && status.nextRun != null ? `Next ${formatWhen(status.nextRun)}` : null
            const tone = batteryHeatTone(status)
            return (
              <li key={s.id} className="flex flex-wrap items-center gap-x-3 gap-y-2 py-2.5 max-sm:relative max-sm:justify-end">
                {/* On a phone the text has the whole width (the switch beside the name) and the buttons a row of their own. */}
                <div className={cn("min-w-0 flex-1 basis-full sm:basis-0", !s.enabled && !running && "opacity-60")}>
                  <div className="flex min-h-6 items-center pr-14 sm:min-h-0 sm:pr-0"><div className="t-md truncate">{title}</div></div>
                  <div className="t-xs mt-0.5">
                    {daySummary(s.daysOfWeek, s.oneTime)} · {batteryHeatTimes(s)} · {batteryHeatLimitText(s.maxMinutes)}{temps ? ` · ${temps}` : ""}
                  </div>
                  <div className={cn("t-xs mt-0.5", tone === "error" ? "text-red-300" : tone === "heating" ? "text-orange-300" : tone === "warning" ? "text-amber-300" : "text-slate-400")}>
                    {batteryHeatStatusText(status)}
                  </div>
                  {next && <div className="t-xs mt-0.5 text-slate-400">{next}</div>}
                  {status.maybeHeating && (
                    <div className="t-xs mt-0.5 text-orange-300">The car did not answer a start and refused the stop, so it may be heating. The Pi asks it to stop again every 10 minutes</div>
                  )}
                  {needsFixing && (
                    <div className="t-xs mt-0.5 text-amber-300">Needs fixing: edit and save it. Until then it doesn't run and isn't shared with Sentry Mate.</div>
                  )}
                  {overLimit && !needsFixing && (
                    <div className="t-xs mt-0.5 text-amber-300">Over the limit of {data.maxSchedules}: delete another schedule. Until then this one doesn't run and isn't shared with Sentry Mate.</div>
                  )}
                  <OriginBadge sync={sync} id={syncId("battery-heat", s.id)} />
                  <RowState busy={busy ? "Saving…" : null} error={errorOn(`battery-heat-${s.id}`)} />
                </div>
                {(running || status.maybeHeating) && (
                  <button type="button" className={secondaryButton} disabled={busy} onClick={() => onStop(s)} aria-label={`Stop ${title}`}>
                    Stop
                  </button>
                )}
                {!running && (
                  <button type="button" className={secondaryButton} disabled={busy} onClick={() => onRun(s)} aria-label={`Run ${title} now`}>
                    Run now
                  </button>
                )}
                <span className="inline-flex max-sm:absolute max-sm:right-0 max-sm:top-2.5">
                  <input type="checkbox" className="toggle-switch" checked={s.enabled} disabled={busy}
                    aria-label={`${title} enabled`} onChange={() => onToggle(s)} />
                </span>
                <button type="button" className={iconButton} aria-label={`Edit ${title}`} onClick={() => onEdit(s)} disabled={busy}>
                  <EditIcon className="h-4 w-4" />
                </button>
                <button type="button" className={iconButton} aria-label={`Delete ${title}`} onClick={() => onDelete(s)} disabled={busy}>
                  <DeleteIcon className="h-4 w-4" />
                </button>
              </li>
            )
          })}
        </ul>
      )}
    </section>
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

async function sendWinterTest(action: "start" | "stop", method: WinterMethod): Promise<{ ok: boolean; text: string }> {
  try {
    const res = await fetch("/api/winter-precondition/test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action, method }),
    })
    const body = await readBody(res)
    if (!res.ok) return { ok: false, text: errorText(body, `Failed (${res.status}).`) }
    // "Already", a joined test, a release or shared heating: the Pi's own words.
    const special = body.already === true || body.released === true || body.verb === "test" ||
      (action === "stop" && typeof body.message === "string" && body.message.startsWith("Heating continues"))
    if (special && typeof body.message === "string") return { ok: true, text: body.message }
    return { ok: true, text: action === "start" ? "Started. The car accepted it. It stops by itself within 30 minutes." : "Stopped. The car accepted it." }
  } catch {
    return { ok: false, text: "Couldn't reach the Pi. Try again." }
  }
}

/** Sends one start or stop now, ignoring the window and temperatures, so a
 *  heat method can be tried by hand. */
function WinterTest({ savedMethod, onDone }: { savedMethod: WinterMethod; onDone: () => void }) {
  const [method, setMethod] = useState<WinterMethod>(savedMethod)
  const [busy, setBusy] = useState<"start" | "stop" | null>(null)
  const [result, setResult] = useState<{ ok: boolean, text: string } | null>(null)

  async function send(action: "start" | "stop") {
    setBusy(action)
    setResult(null)
    const answer = await sendWinterTest(action, method)
    setResult(answer)
    if (answer.ok) onDone()
    setBusy(null)
  }

  return (
    <div className="space-y-2 rounded-lg border border-white/5 bg-white/[0.02] p-3">
      <p className="text-sm font-medium text-slate-200">Test now</p>
      <p className="text-xs text-slate-500">Starts or stops heating right away, ignoring the time window. Wakes the car if needed. The car must be in Park. A test stops by itself at the warm-up's stop temperature, after 30 minutes, when unplugged or when the car leaves Park.</p>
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

/** A section of the warm-up card that opens and closes; the page remembers it. */
function Fold({ title, storageKey, force = false, children }: { title: string; storageKey: string; force?: boolean; children: ReactNode }) {
  const [open, setOpen] = useState<boolean>(() => {
    try { return localStorage.getItem(storageKey) === "1" } catch { return false }
  })
  return (
    <details className="rounded-lg border border-white/10 bg-white/[0.02]" open={open || force}>
      <summary className="flex cursor-pointer list-none items-center justify-between px-3 py-2 text-sm text-slate-200"
        onClick={e => {
          e.preventDefault()
          // Unsaved changes in it stay in sight.
          if (force) return
          setOpen(!open)
          try { localStorage.setItem(storageKey, open ? "0" : "1") } catch { /* not remembered */ }
        }}>
        {title}
        <ExpandMoreIcon className={cn("h-4 w-4 text-slate-400 transition-transform", (open || force) && "rotate-180")} />
      </summary>
      <div className="space-y-4 border-t border-white/5 p-3">{children}</div>
    </details>
  )
}

function WinterCard({ sync, onChanged }: { sync: SyncState; onChanged: () => void }) {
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
  // The last save ended the hold of a "Stop heating" (Q122).
  const [holdLifted, setHoldLifted] = useState(false)
  const [saving, setSaving] = useState(false)

  const saved = server?.settings ?? null
  const lowF = lowText == null ? draft.lowF : inputToF(lowText, tempF)
  const highF = highText == null ? draft.highF : inputToF(highText, tempF)
  const targetF = targetText == null ? draft.targetF : inputToF(targetText, tempF)
  const merged: WinterSettings = { ...draft, lowF: lowF ?? Number.NaN, highF: highF ?? Number.NaN, targetF: targetF ?? Number.NaN }
  const changes = saved ? winterChanges(saved, merged) : {}
  const dirty = Object.keys(changes).length > 0 || pass !== "" || clearPass
  useHoldReload(dirty)
  // Polls must not overwrite what the user is typing.
  const dirtyRef = useRef(dirty)
  useEffect(() => { dirtyRef.current = dirty })
  // Only the newest read may write the card, and a save makes every read
  // started before its answer old: a poll the Pi answered from the state
  // before the save can't bring the old settings back.
  const fetchSeq = useRef(0)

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
    const seq = ++fetchSeq.current
    try {
      const res = await fetch("/api/winter-precondition", { cache: "no-store" })
      const body = await readBody(res)
      if (seq !== fetchSeq.current) return
      if (!res.ok) { setLoadError(errorText(body, `Couldn't load (${res.status}).`)); return }
      setLoadError(null)
      adopt(body as unknown as WinterResponse, false)
    } catch {
      if (seq === fetchSeq.current) setLoadError("Couldn't reach the Pi.")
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
    setHoldLifted(false)
    fetchSeq.current++
    try {
      const res = await fetch("/api/winter-precondition", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      })
      const reply = await readBody(res)
      // A read started while the save was on its way may hold the old state.
      fetchSeq.current++
      if (!res.ok) { setSaveError(errorText(reply, `Couldn't save (${res.status}).`)); return }
      setPass("")
      setClearPass(false)
      adopt(reply as unknown as WinterResponse, true)
      setHoldLifted((reply as unknown as WinterResponse).holdLifted === true)
      onChanged()
    } catch {
      setSaveError("Couldn't reach the Pi. Try again.")
    } finally {
      setSaving(false)
    }
  }

  const set = (patch: Partial<WinterSettings>) => { setDraft(d => ({ ...d, ...patch })); setSaveError(null); setHoldLifted(false) }
  const unit = tempF ? "°F" : "°C"
  const status = server?.status
  const notSetUp = saved != null && (saved.mqttUrl.trim() === "" || saved.mqttPrefix.trim() === "")
  // The switch is outside the settings, so it alone does not open them.
  const settingsChanged = pass !== "" || clearPass || Object.keys(changes).some(key => key !== "enabled")
  const [stopping, setStopping] = useState(false)
  const [stopResult, setStopResult] = useState<{ ok: boolean; text: string } | null>(null)

  async function stopHeating(method: WinterMethod) {
    setStopping(true)
    setStopResult(null)
    setStopResult(await sendWinterTest("stop", method))
    setStopping(false)
    void fetchState()
    onChanged()
  }

  return (
    <section className="glass-card space-y-3 p-4">
      <div>
        <h2 className="flex items-center gap-2 text-sm font-semibold text-slate-200">
          <LocalFireDepartmentIcon className="h-4 w-4 text-orange-400" /> Winter battery warm-up
        </h2>
      </div>

      {loadError && !server && <p className="text-sm text-red-300" role="alert">{loadError}</p>}

      {server && (
        <>
          <Toggle label="Warm the battery" checked={draft.enabled} onChange={enabled => set({ enabled })} disabled={saving} />

          {status && (
            <div className="flex items-start justify-between gap-3">
              <div className="min-w-0 text-sm" role="status" data-testid="winter-summary">
                <p className={status.heating || status.maybeHeating ? "text-orange-300" : "text-slate-200"}>{winterSummary(status, server.settings, tempF)}</p>
                {(winterTestText(status) || winterHeldText(status)) && <p className="t-xs mt-0.5">{winterTestText(status) || winterHeldText(status)}</p>}
                {status.maybeHeating && <p className="t-xs mt-0.5 text-orange-300">It may be heating: the car did not answer a start.</p>}
                {status.lastError && <p className="t-xs mt-0.5 text-red-300">{status.lastError}</p>}
              </div>
              {(status.heating || status.maybeHeating) && (
                <button type="button" className={cn(secondaryButton, "shrink-0")} disabled={stopping} aria-label="Stop the warm-up's heating"
                  onClick={() => void stopHeating(status.heatingMethod ?? server.settings.method)}>
                  {stopping ? "Stopping…" : "Stop"}
                </button>
              )}
            </div>
          )}
          {stopResult && <p className={cn("text-sm", stopResult.ok ? "text-emerald-300" : "text-red-300")} role={stopResult.ok ? "status" : "alert"}>{stopResult.text}</p>}

          <Fold title="Settings" storageKey="winter-settings-open" force={notSetUp || settingsChanged || saveError != null}>
          <div>
        <p className="t-xs mt-1">
          Keeps the battery warm on cold days so the car is ready when you get in. Only runs while the car is plugged in
          and in Park, and only starts inside your time window.
        </p>
        <p className="t-xs mt-1">Heating always stops if the car is unplugged or shifted out of Park.</p>
        <p className="t-xs mt-1">
          Sentry Mate sends the battery temperature. The Pi never wakes the car to read it; with no fresh reading it waits.
        </p>
          </div>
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
          </Fold>

          {saveError && <p className="rounded-lg border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-300" role="alert">{saveError}</p>}
          {holdLifted && <p className="text-sm text-emerald-300" role="status">Saved. Heating may start now.</p>}

          {/* In sight once there is something to save, also with the settings closed. */}
          <div className={cn("flex items-center justify-end gap-2", !dirty && !saving && "hidden")}>
            <span className="t-xs mr-auto text-amber-300">Not saved yet</span>
            <button type="button" className={secondaryButton} onClick={revert} disabled={!dirty || saving}>Cancel</button>
            <button type="button" className={primaryButton} onClick={() => void submit()} disabled={!dirty || saving}>
              {saving ? "Saving…" : "Save"}
            </button>
          </div>

          <Fold title="Details and test" storageKey="winter-details-open">
          {status && (
            <dl className="grid grid-cols-1 gap-x-4 gap-y-0.5 rounded-lg sm:grid-cols-[auto_1fr] sm:gap-y-1.5 [&>dd]:mb-1.5 sm:[&>dd]:mb-0 border border-white/5 bg-white/[0.02] p-3 text-sm">
              <dt className="text-slate-500">Status</dt>
              <dd className="text-slate-200">
                {winterStateText(status, tempF)}
                {winterTestText(status) && <span className="text-orange-300"> · {winterTestText(status)}</span>}
                {winterHeldText(status) && <span className="text-slate-400" data-testid="winter-held"> · {winterHeldText(status)}</span>}
                {status.maybeHeating && <span className="text-orange-300"> · The car did not answer a start, so it may be heating. The Pi tries again or stops it</span>}
                {status.state === "not-in-park" && <span className="text-slate-500"> · heating starts only once the car is in Park</span>}
              </dd>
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
                      {formatReadingC(status.packTempMinC, tempF)} coldest
                      {status.packTempMaxC != null && <> · {formatReadingC(status.packTempMaxC, tempF)} warmest</>}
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
                  {lastActionText(status.lastAction)}{status.lastActionAt != null && <span className="text-slate-500"> · {formatUnixClock(status.lastActionAt)}</span>}
                </dd>
              </>}
              {status.lastError && <>
                <dt className="text-slate-500">Last error</dt>
                <dd className="text-red-300">{status.lastError}</dd>
              </>}
            </dl>
          )}

          <OriginBadge sync={sync} id="wu" />

          {saved && <WinterTest savedMethod={saved.method} onDone={() => { void fetchState(); onChanged() }} />}
          </Fold>
        </>
      )}
    </section>
  )
}
