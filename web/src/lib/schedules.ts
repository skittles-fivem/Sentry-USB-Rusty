// Helpers for the Schedules page: the car's charge and precondition
// schedules (read and written over the Pi's Bluetooth key) and the winter
// battery warm-up. Kept free of React so they can be tested on their own.

export interface CarLocation {
  latitude: number
  longitude: number
}

export interface ChargeSchedule {
  id: number
  name: string
  daysOfWeek: number
  startEnabled: boolean
  startTime: number
  endEnabled: boolean
  endTime: number
  oneTime: boolean
  enabled: boolean
  latitude: number
  longitude: number
}

export interface PreconditionSchedule {
  id: number
  name: string
  daysOfWeek: number
  preconditionTime: number
  oneTime: boolean
  enabled: boolean
  latitude: number
  longitude: number
}

export interface SchedulesResponse {
  charge: ChargeSchedule[]
  precondition: PreconditionSchedule[]
  maxCharge: number | null
  maxPrecondition: number | null
  carLocation: CarLocation | null
  /** How the schedules are shared with Sentry Mate (absent on an older Pi). */
  sync?: SyncView | null
}

/** The car's lists as the Pi last read them, sent when it can't read them now. */
export interface LastRead {
  atMs: number
  charge: ChargeSchedule[]
  precondition: PreconditionSchedule[]
  /** Schedules in the car that this copy can't show. */
  leftOut: number
}

/** "Last read 5:30 PM", with the day when it was not today. */
export function lastReadText(last: LastRead, now: Date = new Date(), locale?: string): string {
  const at = new Date(last.atMs)
  const time = at.toLocaleTimeString(locale, { hour: "numeric", minute: "2-digit" })
  if (at.toDateString() === now.toDateString()) return `Last read ${time}`
  return `Last read ${at.toLocaleDateString(locale, { month: "short", day: "numeric" })}, ${time}`
}

// ─── Sharing with Sentry Mate (the Pi's schedule store) ─────────────────────

/** Who made a change: Sentry Mate, the car (or the Tesla app), or this Pi. */
export type SyncOrigin = "sm" | "car" | "pi"

export interface SyncItem {
  ver: number
  origin: SyncOrigin
  /** Pi wall time in ms. */
  atMs: number
}

export type NotShared = "unpaired" | "control_off" | "group_off" | "tz_unknown"

/** `GET /api/carlink/sched`, also `sync` in the three schedule responses. */
export interface SyncView {
  /** The list version Sentry Mate sees. */
  ver: number
  /** Publishes so far. */
  n: number
  shared: boolean
  tz: string | null
  tzUnknown: boolean
  /** When the last list went out (Pi wall ms). */
  sentMs: number | null
  carRead: { state: string; okMs: number | null; unaddressable: number }
  /** Per item id: "ch-<id>", "pc-<id>", "bh-<id>", "wu". */
  items: Record<string, SyncItem>
  /** The item whose car write is not read back yet. */
  unconfirmed: string | null
  origin: SyncOrigin
  atMs: number
  paired: boolean
  notShared?: NotShared
}

// ─── Car schedule edits from this page (v1.3, Q106) ─────────────────────────

/**
 * The body of a car schedule save: the schedule plus the list version the
 * page was loaded with, so the Pi can tell when it changed since.
 */
export function carSaveBody(schedule: object, ver: number | null | undefined): string {
  return JSON.stringify(ver == null ? schedule : { ...schedule, ver })
}

/** The path of a car schedule delete, with the page's list version. */
export function carDeletePath(kind: ScheduleKind, id: number, ver: number | null | undefined): string {
  return `/api/schedules/${kind}/${id}${ver == null ? "" : `?ver=${ver}`}`
}

/**
 * What the page says when a car schedule change was not made, and whether it
 * reloads the list: it changed on the Pi or in the car since the page loaded.
 * Not in Park, an unreadable gear and the 75 s limit come with the Pi's own words.
 */
export function carEditFailure(status: number, body: Record<string, unknown>, action: "save" | "delete" = "save"): { message: string; reload: boolean } {
  const error = typeof body.error === "string" && body.error ? body.error : null
  if (body.changed === true) {
    return { message: "This changed on the Pi or in the car since the page loaded. Nothing was sent. The list has been reloaded; check it and try again.", reload: true }
  }
  if (body.notInPark === true) return { message: error ?? "Car schedules can be changed only in Park", reload: false }
  if (body.gearUnknown === true) return { message: error ?? "The car's gear could not be read, so nothing was sent", reload: false }
  if (body.timedOut === true) return { message: error ?? "Timed out: nothing was sent to the car", reload: false }
  return { message: error ?? `Couldn't ${action} the schedule (${status}).`, reload: false }
}

/** The car was asleep at the last read: saving a car schedule wakes it. */
export function savingWakesCar(sync: SyncView | null | undefined): boolean {
  return sync?.carRead.state === "asleep"
}

/**
 * The note under the car-schedule editor (Q106). The car can fall asleep after
 * the list was read, so when the last read found it awake the note still says
 * a save wakes a sleeping car.
 */
export function carEditNote(sync: SyncView | null | undefined): string {
  return savingWakesCar(sync)
    ? "Car schedules can be changed only in Park. Saving will wake the car."
    : "Car schedules can be changed only in Park. Saving wakes the car if it is asleep."
}

/** The store's id of a row: the same ids Sentry Mate uses. */
export function syncId(kind: ScheduleKind | "battery-heat", id: number): string {
  return `${kind === "charge" ? "ch" : kind === "precondition" ? "pc" : "bh"}-${id}`
}

/** "12 s ago", "5 min ago", from two ms times. */
export function agoText(thenMs: number, nowMs: number): string {
  const secs = Math.max(0, Math.round((nowMs - thenMs) / 1000))
  return secs < 60 ? `${secs} s ago` : formatAge(secs)
}

/**
 * The sync chip's text, or null when it is hidden (not paired). Shared:
 * "Shared with Sentry Mate · list v412 · sent 12 s ago".
 */
export function syncChipText(sync: SyncView | null | undefined, nowMs: number): { tone: "ok" | "muted" | "warn"; text: string } | null {
  if (!sync || !sync.paired) return null
  if (sync.shared) {
    const sent = sync.sentMs != null ? ` · sent ${agoText(sync.sentMs, nowMs)}` : " · not sent yet"
    return { tone: "ok", text: `Shared with Sentry Mate · list v${sync.ver}${sent}` }
  }
  switch (sync.notShared) {
    case "control_off": return { tone: "muted", text: "Sentry Mate control is off" }
    case "group_off": return { tone: "muted", text: "Not shared: turn on Schedules in Settings › Sentry Mate control" }
    case "tz_unknown": return { tone: "warn", text: "Set the Pi's time zone to share schedules" }
    default: return { tone: "muted", text: "Not shared with Sentry Mate" }
  }
}

/** "Car copy as of 14:02 (car asleep)", or null before the first read. */
export function carCopyText(sync: SyncView | null | undefined, locale?: string): string | null {
  if (!sync || !sync.paired || sync.carRead.okMs == null) return null
  const at = new Date(sync.carRead.okMs).toLocaleTimeString(locale, { hour: "numeric", minute: "2-digit" })
  const why = sync.carRead.state === "asleep" ? " (car asleep)" : sync.carRead.state === "failed" ? " (last read failed)" :
    sync.carRead.state === "no_ble" ? " (no Bluetooth)" : ""
  return `Car copy as of ${at}${why}`
}

/** "2 schedules in the car can't be shown in Sentry Mate", or null. */
export function unaddressableText(sync: SyncView | null | undefined): string | null {
  const n = sync?.paired ? sync.carRead.unaddressable : 0
  if (!n) return null
  return `${n} schedule${n === 1 ? "" : "s"} in the car can't be shown in Sentry Mate`
}

/** A row's badge: who changed it last, or that a car write is not read back yet. */
export function originBadgeText(sync: SyncView | null | undefined, id: string, nowMs: number): string | null {
  if (!sync || !sync.paired) return null
  if (sync.unconfirmed === id) return "Sent; not read back yet"
  const item = sync.items[id]
  if (!item) return null
  const who = item.origin === "sm" ? "Set from Sentry Mate" : item.origin === "car" ? "Changed in the car or Tesla app" : "Set here"
  return `${who} · ${agoText(item.atMs, nowMs)}`
}

export type ScheduleKind = "charge" | "precondition"

// ─── Days ────────────────────────────────────────────────────────────────────

// The car's mask puts Sunday in bit 0, the same order as Date.getDay().
export const DAY_LABELS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const
export const EVERY_DAY = 127
export const WEEKDAYS = 62
export const WEEKENDS = 65

export function dayOn(mask: number, day: number): boolean {
  return (mask & (1 << day)) !== 0
}

export function toggleDay(mask: number, day: number): number {
  return (mask ^ (1 << day)) & EVERY_DAY
}

/** "Every day", "Weekdays", "Weekends", "Mon, Wed, Fri" or "One time". */
export function daySummary(mask: number, oneTime: boolean): string {
  if (oneTime) return "One time"
  const m = mask & EVERY_DAY
  if (m === EVERY_DAY) return "Every day"
  if (m === WEEKDAYS) return "Weekdays"
  if (m === WEEKENDS) return "Weekends"
  if (m === 0) return "No days"
  // Monday first, as people read a week; Sunday last.
  const order = [1, 2, 3, 4, 5, 6, 0]
  return order.filter(d => dayOn(m, d)).map(d => DAY_LABELS[d]).join(", ")
}

// ─── Times ───────────────────────────────────────────────────────────────────

/** 1380 -> "23:00", the value a time input takes. */
export function minutesToInput(minutes: number): string {
  const m = Math.min(1439, Math.max(0, Math.round(minutes)))
  return `${String(Math.floor(m / 60)).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`
}

/** "23:00" -> 1380, or null when it isn't a time. */
export function inputToMinutes(value: string): number | null {
  const match = /^(\d{1,2}):(\d{2})$/.exec(value.trim())
  if (!match) return null
  const h = Number(match[1])
  const m = Number(match[2])
  if (h > 23 || m > 59) return null
  return h * 60 + m
}

const clocks = new Map<string, Intl.DateTimeFormat>()

/**
 * "11:00 PM", or "23:00" where the browser uses a 24-hour clock. The time is
 * the car's local time, so it is shown as is, never shifted to the browser's
 * time zone.
 */
export function formatMinutes(minutes: number, locale?: string): string {
  const key = locale ?? ""
  let clock = clocks.get(key)
  if (!clock) {
    // A 24-hour clock reads "06:00", like the car's own screen; some
    // languages would otherwise print "6:00".
    const hour12 = new Intl.DateTimeFormat(locale, { hour: "numeric" }).resolvedOptions().hour12
    clock = new Intl.DateTimeFormat(locale, { hour: hour12 ? "numeric" : "2-digit", minute: "2-digit", timeZone: "UTC" })
    clocks.set(key, clock)
  }
  return clock.format(Math.round(minutes) * 60_000)
}

/** "Start 11:00 PM · End 6:00 AM", "Start 11:00 PM" or "End 6:00 AM". */
export function chargeTimes(s: Pick<ChargeSchedule, "startEnabled" | "startTime" | "endEnabled" | "endTime">, locale?: string): string {
  const parts: string[] = []
  if (s.startEnabled) parts.push(`Start ${formatMinutes(s.startTime, locale)}`)
  if (s.endEnabled) parts.push(`End ${formatMinutes(s.endTime, locale)}`)
  return parts.join(" · ")
}

export function preconditionTimes(s: Pick<PreconditionSchedule, "preconditionTime">, locale?: string): string {
  return `Ready by ${formatMinutes(s.preconditionTime, locale)}`
}

// ─── Validation (mirrors the Pi's checks, so most mistakes show at once) ─────

export function validateName(name: string): string | null {
  if ([...name].length > 40) return "Name can be at most 40 characters."
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f]/.test(name)) return "Name can't contain control characters."
  return null
}

export function validateLocation(latitude: number, longitude: number): string | null {
  if (!Number.isFinite(latitude) || !Number.isFinite(longitude)) return "Enter a latitude and longitude."
  if (Math.abs(latitude) > 90 || Math.abs(longitude) > 180) return "That location isn't on the map."
  if (latitude === 0 && longitude === 0) return "Enter a real location."
  return null
}

function validateCommon(s: { name: string; daysOfWeek: number; oneTime: boolean; latitude: number; longitude: number }): string | null {
  const name = validateName(s.name)
  if (name) return name
  if (!s.oneTime && (s.daysOfWeek & EVERY_DAY) === 0) return "Pick at least one day."
  return validateLocation(s.latitude, s.longitude)
}

function validTime(minutes: number): boolean {
  return Number.isInteger(minutes) && minutes >= 0 && minutes <= 1439
}

export function validateCharge(s: ChargeSchedule): string | null {
  const common = validateCommon(s)
  if (common) return common
  if (!s.startEnabled && !s.endEnabled) return "Turn on a start time, an end time or both."
  if (s.startEnabled && !validTime(s.startTime)) return "Enter a start time."
  if (s.endEnabled && !validTime(s.endTime)) return "Enter an end time."
  return null
}

export function validatePrecondition(s: PreconditionSchedule): string | null {
  const common = validateCommon(s)
  if (common) return common
  if (!validTime(s.preconditionTime)) return "Enter a ready-by time."
  return null
}

/** "Charge" or "Precondition" when the schedule has no name. */
export function scheduleTitle(kind: ScheduleKind, name: string): string {
  const trimmed = name.trim()
  if (trimmed) return trimmed
  return kind === "charge" ? "Charge" : "Precondition"
}

/** "45.1234, -122.5678" */
export function formatCoords(latitude: number, longitude: number): string {
  return `${latitude.toFixed(4)}, ${longitude.toFixed(4)}`
}

// ─── Temperatures ────────────────────────────────────────────────────────────

export function fToC(f: number): number {
  return (f - 32) * 5 / 9
}

export function cToF(c: number): number {
  return c * 9 / 5 + 32
}

/** A Fahrenheit value in the unit the user picked: "52°F" or "11°C". */
export function formatTempF(f: number, useF: boolean): string {
  return useF ? `${Math.round(f)}°F` : `${Math.round(fToC(f))}°C`
}

/** A Celsius reading (the car's own unit) in the unit the user picked. */
export function formatTempC(c: number, useF: boolean): string {
  return formatTempF(cToF(c), useF)
}

/** A battery reading from the car, with one decimal (the car gives 0.5 °C steps). */
export function formatReadingC(c: number, useF: boolean): string {
  return useF ? `${cToF(c).toFixed(1)}°F` : `${c.toFixed(1)}°C`
}

/**
 * What a typed temperature means in °F, the unit the Pi stores. Whole
 * degrees either way, so a value typed in °C round-trips to what was typed.
 */
export function inputToF(value: string, useF: boolean): number | null {
  if (value.trim() === "") return null
  const n = Number(value)
  if (!Number.isFinite(n)) return null
  return Math.round(useF ? n : cToF(n))
}

export function fToInput(f: number, useF: boolean): string {
  return String(Math.round(useF ? f : fToC(f)))
}

// ─── Winter warm-up ──────────────────────────────────────────────────────────

export type WinterMethod = "manual" | "climate" | "max"

export const WINTER_METHODS: readonly WinterMethod[] = ["manual", "climate", "max"]

/** "range": keep between the low and high marks. "once": from the window's start, heat to the target, then not again until the next window. */
export type WinterMode = "range" | "once"

export const WINTER_MODES: readonly WinterMode[] = ["range", "once"]

export interface WinterSettings {
  enabled: boolean
  mode: WinterMode
  lowF: number
  highF: number
  /** Warm once: heat until the coldest cell is at least this. */
  targetF: number
  method: WinterMethod
  /** The time window heating may start in, minutes after midnight on the Pi's clock. */
  windowStart: number
  windowEnd: number
  /** Days the window starts on, Sunday in bit 0 like the schedules. */
  windowDays: number
  mqttUrl: string
  mqttUser: string
  mqttPassSet: boolean
  mqttPrefix: string
  mqttPin: string
  mqttAllowPlain: boolean
}

export type WinterState =
  "off" | "not-configured" | "no-data" | "unplugged" | "not-in-park" | "outside-window" | "waiting" | "heating" | "cooldown" |
  "done" | "error"

/** Where a plug or gear reading came from: Sentry Mate's live CAN data, or the Pi's Bluetooth telemetry. */
export type WinterSource = "sentry-mate" | "bluetooth"

export type WinterGear = "P" | "R" | "N" | "D"

export interface WinterStatus {
  state: WinterState
  mqtt: "off" | "connecting" | "connected" | "error"
  mqttDetail: string | null
  packTempMinC: number | null
  packTempMaxC: number | null
  tempAgeSecs: number | null
  canLive: boolean
  inWindow: boolean | null
  mode?: WinterMode
  /** Warm once: this window's warm-up is finished. */
  doneForToday?: boolean
  pluggedIn: boolean | null
  pluggedInSource?: WinterSource | null
  gear?: WinterGear | null
  gearSource?: WinterSource | null
  heating: boolean
  /** The method that started the heating now running; it is also the one that stops it. */
  heatingMethod: WinterMethod | null
  heatingSince: number | null
  /** The car gave no answer to a start with this method, so it may be heating. */
  maybeHeating?: WinterMethod | null
  lastAction: string | null
  lastActionAt: number | null
  lastError: string | null
  /** A tracked test run is heating (the page's Test now, or Sentry Mate's). */
  test?: boolean
  testFrom?: "pi" | "sentry-mate" | null
  testEndsInSecs?: number | null
  /** A "Stop heating" holds automatic heating back until the next window. */
  held?: boolean
  /** That hold was taken while the Pi's clock was not synced: it lasts until the clock syncs, or until the warm-up is switched off and on (Q120). */
  heldUntilClockSet?: boolean
  /** The car's manual battery preconditioning status, read before the last manual start. */
  manualPreconStatus: ManualPreconStatus | null
  manualPreconStatusAt: number | null
}

export type ManualPreconStatus = "Idle" | "Heating" | "KeepHot"

/** The car's manual battery preconditioning status in words. */
export function manualPreconStatusText(status: ManualPreconStatus): string {
  return status === "Heating" ? "Heating the battery" : status === "KeepHot" ? "Keeping the battery warm" : "Idle"
}

export interface WinterResponse {
  settings: WinterSettings
  status: WinterStatus
  sync?: SyncView | null
  /** Only in the answer to a save: it ended the hold of a "Stop heating" (Q122). */
  holdLifted?: boolean
}

/**
 * The hold of a "Stop heating", or null when nothing is held back. After an
 * off that failed the heating is still on record, so it says what is held.
 * A hold taken while the Pi's clock was not synced lasts until the clock syncs,
 * or until the warm-up is switched off and on (Q120).
 */
export function winterHeldText(status: Pick<WinterStatus, "held" | "heldUntilClockSet" | "state">): string | null {
  if (!status.held) return null
  const until = status.heldUntilClockSet
    ? "until the Pi's clock syncs over the internet, or until you switch the warm-up off and on"
    : "until the next window"
  return status.state === "heating" ? `Automatic heating held ${until}` : `Stopped ${until}`
}

/** "Test (from Sentry Mate) · ends in 25 min", or null when no test runs. */
export function winterTestText(status: Pick<WinterStatus, "test" | "testFrom" | "testEndsInSecs">): string | null {
  if (!status.test) return null
  const from = status.testFrom === "sentry-mate" ? "Test (from Sentry Mate)" : "Test"
  const ends = status.testEndsInSecs != null ? ` · ends in ${Math.max(1, Math.ceil(status.testEndsInSecs / 60))} min at the latest` : ""
  return from + ends
}

const LAST_ACTIONS: Record<string, string> = {
  "manual-precondition-start": "Start battery heating",
  "manual-precondition-stop": "Stop battery heating",
  "climate-on": "Turn climate on",
  "climate-off": "Turn climate off",
  "precondition-max-on": "Turn Max (Defrost) on",
  "precondition-max-off": "Turn Max (Defrost) off",
}

/** The last action in words; "released", "gave-up" and "asleep" are explained. */
export function lastActionText(action: string): string {
  if (action === "released") return "Climate was left on because the car is not in Park"
  if (action === "gave-up") return "Nothing was sent: the Pi could not tell whether the car is in Park"
  if (action === "asleep") return "Heating ended: the car is asleep. Nothing was sent"
  return LAST_ACTIONS[action] ?? action
}

export const WINTER_DEFAULTS: WinterSettings = {
  enabled: false,
  mode: "range",
  lowF: 40,
  highF: 70,
  targetF: 60,
  method: "manual",
  windowStart: 5 * 60,
  windowEnd: 8 * 60,
  windowDays: EVERY_DAY,
  mqttUrl: "",
  mqttUser: "",
  mqttPassSet: false,
  mqttPrefix: "sentrymate",
  mqttPin: "",
  mqttAllowPlain: false,
}

/** "aa:BB…" or "aabb…" -> 64 lowercase hex digits, "" for empty, null when it isn't a SHA-256. */
export function normalizePin(pin: string): string | null {
  const hex = pin.trim().replace(/:/g, "").toLowerCase()
  if (hex === "") return ""
  return /^[0-9a-f]{64}$/.test(hex) ? hex : null
}

function validMqttUrl(url: string, allowPlain: boolean): string | null {
  const match = /^(mqtts?):\/\/([^/:?#\s]+)(?::(\d{1,5}))?\/?$/.exec(url)
  if (!match) return "Use mqtts://host or mqtts://host:port for the broker."
  if (match[3] !== undefined) {
    const port = Number(match[3])
    if (port < 1 || port > 65535) return "The broker port must be 1 to 65535."
  }
  if (match[1] === "mqtt" && !allowPlain) return "mqtt:// is unencrypted. Use mqtts://, or allow unencrypted MQTT."
  return null
}

/** The Pi's rules for the warm-up settings; null when they are fine. */
export function validateWinter(s: WinterSettings): string | null {
  if (!Number.isFinite(s.lowF) || s.lowF < -20 || s.lowF > 80) return "Heat when below must be between -20°F and 80°F."
  if (!Number.isFinite(s.highF) || s.highF < s.lowF + 5 || s.highF > 100) return "Stop at must be at least 5°F above the start, and at most 100°F."
  if (!WINTER_MODES.includes(s.mode)) return "Pick Keep in range or Warm once."
  if (!Number.isFinite(s.targetF) || s.targetF < 32 || s.targetF > 100) return "Warm to must be between 32°F and 100°F."
  if (!WINTER_METHODS.includes(s.method)) return "Pick how to heat."
  const time = (m: number) => Number.isInteger(m) && m >= 0 && m <= 1439
  if (!time(s.windowStart)) return "Enter a start time for the time window."
  if (!time(s.windowEnd)) return "Enter an end time for the time window."
  if (s.windowStart === s.windowEnd) return "The time window's start and end must differ."
  if (!Number.isInteger(s.windowDays) || s.windowDays < 1 || s.windowDays > EVERY_DAY) return "Pick at least one day for the time window."
  const url = s.mqttUrl.trim()
  if (url) {
    const bad = validMqttUrl(url, s.mqttAllowPlain)
    if (bad) return bad
  }
  const prefix = s.mqttPrefix
  if (prefix.length < 1 || prefix.length > 64 || !/^[A-Za-z0-9_/-]+$/.test(prefix) || prefix.startsWith("/") || prefix.endsWith("/"))
    return "Topic prefix can use letters, numbers, _ - and /, and can't start or end with /."
  if (normalizePin(s.mqttPin) === null) return "The certificate pin must be a SHA-256 (64 hex digits)."
  if (s.enabled && !url) return "Set up the Sentry Mate connection before turning this on."
  return null
}

/** "just now", "5 min ago", "2 h ago", "3 days ago". */
export function formatAge(secs: number): string {
  if (secs < 60) return "just now"
  if (secs < 3600) return `${Math.floor(secs / 60)} min ago`
  if (secs < 86400) return `${Math.floor(secs / 3600)} h ago`
  const days = Math.floor(secs / 86400)
  return `${days} day${days === 1 ? "" : "s"} ago`
}

/** A unix-seconds moment as a local wall-clock time: "6:10 AM". */
export function formatUnixClock(unixSecs: number, locale?: string): string {
  return new Date(unixSecs * 1000).toLocaleTimeString(locale, { hour: "numeric", minute: "2-digit" })
}

/** The warm-up's state in a few words. */
export function winterStateText(status: WinterStatus, useF: boolean, locale?: string): string {
  switch (status.state) {
    case "off": return "Off"
    case "not-configured": return "Not set up"
    case "no-data": return "Waiting for Sentry Mate"
    case "unplugged": return "Not plugged in"
    case "not-in-park": return "Not in Park"
    case "done": return "Done for today"
    case "outside-window": return "Outside time window"
    case "waiting":
      return status.packTempMinC == null ? "Waiting" : `Waiting (battery ${formatReadingC(status.packTempMinC, useF)})`
    case "heating":
      return status.heatingSince == null ? "Heating" : `Heating since ${formatUnixClock(status.heatingSince, locale)}`
    case "cooldown": return "Cooling down"
    case "error": return status.lastError ? `Error: ${status.lastError}` : "Error"
    default: return String(status.state)
  }
}

function windowDaysText(mask: number): string {
  const days = daySummary(mask, false)
  return ["Every day", "Weekdays", "Weekends"].includes(days) ? days.toLowerCase() : days
}

/** The warm-up in one line: what it does or waits for, then the readings that decide it. */
export function winterSummary(status: WinterStatus, settings: WinterSettings, useF: boolean, locale?: string): string {
  const window = `${formatMinutes(settings.windowStart, locale)} to ${formatMinutes(settings.windowEnd, locale)}`
  const battery = status.packTempMinC == null ? null : `battery ${formatReadingC(status.packTempMinC, useF)}`
  const plug = status.pluggedIn == null ? null : status.pluggedIn ? "plugged in" : "not plugged in"
  const lead = ((): string => {
    switch (status.state) {
      case "off": return "Off"
      case "not-configured": return "Not set up: add the Sentry Mate connection under Settings"
      case "no-data": return "Waiting: no battery temperature from Sentry Mate"
      case "unplugged": return "Waiting: not plugged in"
      case "not-in-park": return "Waiting: not in Park"
      case "outside-window": return `Waiting: outside ${window}${settings.windowDays === EVERY_DAY ? "" : `, ${windowDaysText(settings.windowDays)}`}`
      case "waiting": return (status.mode ?? settings.mode) === "range" ? `Waiting for the battery to drop below ${formatTempF(settings.lowF, useF)}` : "Waiting"
      case "error": return "Not working"
      default: return winterStateText(status, useF, locale)
    }
  })()
  if (status.state === "off" || status.state === "not-configured") return lead
  return [lead, battery, status.state === "unplugged" ? null : plug].filter(Boolean).join(" · ")
}

/** "5:00 AM – 8:00 AM, every day"; a window past midnight says "next day". */
export function winterWindowText(s: Pick<WinterSettings, "windowStart" | "windowEnd" | "windowDays">, locale?: string): string {
  const next = s.windowEnd < s.windowStart ? " next day" : ""
  return `${formatMinutes(s.windowStart, locale)} – ${formatMinutes(s.windowEnd, locale)}${next}, ${windowDaysText(s.windowDays)}`
}

/** "Yes (Sentry Mate)", "No (Bluetooth)", "Unknown". */
export function pluggedInText(status: Pick<WinterStatus, "pluggedIn" | "pluggedInSource">): string {
  if (status.pluggedIn == null) return "Unknown"
  const base = status.pluggedIn ? "Yes" : "No"
  return status.pluggedInSource ? `${base} (${sourceText(status.pluggedInSource)})` : base
}

export function sourceText(source: WinterSource): string {
  return source === "sentry-mate" ? "Sentry Mate" : "Bluetooth"
}

const GEAR_NAMES: Record<WinterGear, string> = { P: "Park", R: "Reverse", N: "Neutral", D: "Drive" }

/** "Park (Sentry Mate)", or null when the gear isn't known. */
export function gearText(status: Pick<WinterStatus, "gear" | "gearSource">): string | null {
  if (!status.gear) return null
  const name = GEAR_NAMES[status.gear] ?? status.gear
  return status.gearSource ? `${name} (${sourceText(status.gearSource)})` : name
}

export function winterModeText(mode: WinterMode): string {
  return mode === "once" ? "Warm once" : "Keep in range"
}

export function mqttStateText(status: Pick<WinterStatus, "mqtt" | "mqttDetail">): string {
  const base = { off: "Off", connecting: "Connecting", connected: "Connected", error: "Error" }[status.mqtt] ?? status.mqtt
  return status.mqttDetail ? `${base}: ${status.mqttDetail}` : base
}

/** Only the settings that differ, for the PUT body. The password is added separately. */
export function winterChanges(saved: WinterSettings, draft: WinterSettings): Partial<Omit<WinterSettings, "mqttPassSet">> {
  const out: Record<string, unknown> = {}
  for (const key of Object.keys(draft) as (keyof WinterSettings)[]) {
    if (key === "mqttPassSet") continue
    if (draft[key] !== saved[key]) out[key] = draft[key]
  }
  return out as Partial<Omit<WinterSettings, "mqttPassSet">>
}

// ─── Battery heat (run by the Pi) ────────────────────────────────────────────

/** Per-day start time keys, Sunday first like the day mask. */
export const DAY_KEYS = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"] as const
export type DayKey = typeof DAY_KEYS[number]

/** Monday first, as people read a week. */
export const WEEK_ORDER = [1, 2, 3, 4, 5, 6, 0] as const

/** The longest heating run; also the safety net when the car is left to finish by itself. */
export const BATTERY_HEAT_CAP_MINUTES = 120

export interface BatteryHeatSchedule {
  id: number
  name: string
  enabled: boolean
  daysOfWeek: number
  oneTime: boolean
  /** Minutes after midnight on the Pi's clock. */
  startTime: number
  /** Start times for days that differ from startTime. */
  times: Partial<Record<DayKey, number>>
  /** Stop after this long; null lets the car finish (2 hours at most). */
  maxMinutes: number | null
  /** Stop when the coldest cell reaches this (°F, needs Sentry Mate). */
  targetF: number | null
  /** Only heat when the coldest cell is below this (°F, needs Sentry Mate). */
  startBelowF: number | null
}

export type BatteryHeatState = "idle" | "waiting" | "heating" | "done" | "error"

export interface BatteryHeatStatus {
  state: BatteryHeatState
  /** Why it waits, or why the last run ended. */
  reason?: string | null
  /** The car's or the helper's own words. */
  detail?: string | null
  since?: number | null
  /** Heating: stops by then at the latest. Waiting: gives up then. */
  until?: number | null
  /** When the last run ended. */
  at?: number | null
  /** The last run did heat the battery (absent on an older Pi). */
  heated?: boolean
  nextRun: number | null
  error: string | null
  /** The last run is over, but the car refused its stop after a start it never answered. */
  maybeHeating?: boolean
}

export interface BatteryHeatResponse {
  /**
   * `needsFixing`: a stored schedule the Pi won't run or share until it is edited.
   * `overLimit`: a valid schedule after the first 20; it won't run or be shared
   * until another one is deleted.
   */
  items: { schedule: BatteryHeatSchedule; status: BatteryHeatStatus; needsFixing?: boolean; overLimit?: boolean }[]
  /** Schedules deleted while heating whose stop failed; the Pi keeps trying. */
  stopping?: { id: number; name: string }[]
  /** Schedules deleted while heating whose stop never got through, until the owner puts them away. */
  stopFailed?: { id: number; name: string; at: number }[]
  maxSchedules: number
  sentryMateConfigured: boolean
  coldestF: number | null
  sync?: SyncView | null
}

/** The start time on a day of the week (Sunday = 0). */
export function startOn(s: Pick<BatteryHeatSchedule, "startTime" | "times">, day: number): number {
  return s.times[DAY_KEYS[day]] ?? s.startTime
}

/**
 * The selected days' start times as one start time plus overrides: the
 * first selected day (Monday first) gives the main time.
 */
export function splitDayTimes(mask: number, perDay: Partial<Record<DayKey, number>>): { startTime: number; times: Partial<Record<DayKey, number>> } {
  const days = WEEK_ORDER.filter(d => dayOn(mask, d))
  const startTime = days.length ? perDay[DAY_KEYS[days[0]]] ?? -1 : -1
  const times: Partial<Record<DayKey, number>> = {}
  for (const d of days) {
    const t = perDay[DAY_KEYS[d]]
    if (t !== undefined && t !== startTime) times[DAY_KEYS[d]] = t
  }
  return { startTime, times }
}

/** "6:00 AM", or "6:00 AM · Tue 5:00 AM · Fri 7:30 AM" with per-day times. */
export function batteryHeatTimes(s: Pick<BatteryHeatSchedule, "startTime" | "times" | "daysOfWeek" | "oneTime">, locale?: string): string {
  const parts = [formatMinutes(s.startTime, locale)]
  if (!s.oneTime) {
    for (const d of WEEK_ORDER) {
      const t = s.times[DAY_KEYS[d]]
      if (t !== undefined && t !== s.startTime && dayOn(s.daysOfWeek, d)) parts.push(`${DAY_LABELS[d]} ${formatMinutes(t, locale)}`)
    }
  }
  return parts.join(" · ")
}

/** "up to 30 min" or "until the car finishes". */
export function batteryHeatLimitText(maxMinutes: number | null): string {
  return maxMinutes == null ? "until the car finishes" : `up to ${maxMinutes} min`
}

/**
 * The Pi's rules for a battery heat schedule; null when it is fine. `useF`:
 * the unit the user types temperatures in, for the limits in messages.
 */
export function validateBatteryHeat(s: BatteryHeatSchedule, sentryMate: boolean, useF = true): string | null {
  const name = validateName(s.name)
  if (name) return name
  if (!Number.isInteger(s.daysOfWeek) || s.daysOfWeek < 1 || s.daysOfWeek > EVERY_DAY) return "Pick at least one day."
  if (!validTime(s.startTime)) return "Enter a start time."
  for (const [day, t] of Object.entries(s.times)) {
    if (t === undefined || !validTime(t)) return `Enter a start time for ${DAY_LABELS[DAY_KEYS.indexOf(day as DayKey)] ?? day}.`
  }
  if (s.maxMinutes != null && (!Number.isInteger(s.maxMinutes) || s.maxMinutes < 5 || s.maxMinutes > BATTERY_HEAT_CAP_MINUTES))
    return `Heat for up to must be 5 to ${BATTERY_HEAT_CAP_MINUTES} minutes, or empty to let the car finish.`
  const range = `between ${formatTempF(32, useF)} and ${formatTempF(100, useF)}`
  if (s.targetF != null && (!Number.isFinite(s.targetF) || s.targetF < 32 || s.targetF > 100)) return `Stop at battery temperature must be ${range}.`
  if (s.startBelowF != null && (!Number.isFinite(s.startBelowF) || s.startBelowF < 32 || s.startBelowF > 100)) return `Start only below must be ${range}.`
  if (s.targetF != null && s.startBelowF != null && s.targetF < s.startBelowF) return "Stop at battery temperature can't be below the start-below temperature."
  if (s.startBelowF != null && !sentryMate) return "Start only below a battery temperature needs Sentry Mate: set up its connection in Winter battery warm-up first."
  return null
}

const BATTERY_HEAT_REASONS: Record<string, string> = {
  "not-plugged-in": "not plugged in",
  "plug-unknown": "no plug reading yet",
  "not-in-park": "not in Park",
  "gear-unknown": "no gear reading",
  "no-temperature": "no live battery temperature",
  "refused": "the car refused",
  "retry": "retrying",
  "missed": "didn't start in time",
  "car-finished": "the car finished",
  "time-limit": "time limit reached",
  "safety-limit": "2-hour safety limit reached",
  "target": "battery reached the target",
  "already-warm": "battery already warm",
  "stopped": "stopped",
  "stop-failed": "the Pi could not confirm that the heating stopped, check the car",
  "unplugged": "unplugged",
}

export function batteryHeatReasonText(reason: string | null | undefined): string {
  return reason ? BATTERY_HEAT_REASONS[reason] ?? reason : ""
}

/** "Thu 6:30 AM"; with the date instead when that is more than 6 days off. */
export function formatWhen(unixSecs: number, locale?: string, now: Date = new Date()): string {
  const at = new Date(unixSecs * 1000)
  const near = Math.abs(at.getTime() - now.getTime()) < 6 * 86_400_000
  return at.toLocaleString(locale, near
    ? { weekday: "short", hour: "numeric", minute: "2-digit" }
    : { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" })
}

/** These ends come only after heating. */
const HEATED_REASONS = ["car-finished", "time-limit", "safety-limit", "target", "unplugged"]

function didHeat(status: BatteryHeatStatus): boolean {
  return status.heated === true || (status.reason != null && HEATED_REASONS.includes(status.reason))
}

/** The colour of a status: a run skipped for a problem is a warning. */
export function batteryHeatTone(status: BatteryHeatStatus): "error" | "heating" | "warning" | "plain" {
  if (status.state === "error" || status.state === "heating") return status.state
  const fine = didHeat(status) || status.reason === "already-warm" || status.reason === "stopped"
  return status.state === "done" && !fine ? "warning" : "plain"
}

/** The schedule's status in a few words. */
export function batteryHeatStatusText(status: BatteryHeatStatus, locale?: string): string {
  const reason = batteryHeatReasonText(status.reason)
  switch (status.state) {
    case "heating": {
      const since = status.since != null ? ` since ${formatUnixClock(status.since, locale)}` : ""
      const until = status.until != null ? `, until ${formatUnixClock(status.until, locale)} at the latest` : ""
      return `Heating${since}${until}`
    }
    case "waiting": {
      const until = status.until != null ? ` (until ${formatUnixClock(status.until, locale)})` : ""
      return `Waiting${reason ? `: ${reason}` : ""}${until}`
    }
    case "done": {
      const at = status.at != null ? ` ${formatWhen(status.at, locale)}` : ""
      if (status.reason === "stopped" && !didHeat(status)) return `Stopped${at}`
      return `${didHeat(status) ? "Heated, ended" : "Skipped"}${at}${reason ? `: ${reason}` : ""}`
    }
    case "error": {
      const words = status.detail ?? status.error
      return `${status.at != null ? `Failed ${formatWhen(status.at, locale)}` : "Error"}${reason ? `: ${reason}` : ""}${words ? ` (${words})` : ""}`
    }
    default: return "Idle"
  }
}
