// Sentry Mate control on this Pi: the `/api/carlink` routes and the `View`
// they answer (docs/car-control-pi-design.md P2.8, P2.9). Every field is
// checked, so a page never shows half a state as if it were the whole.

export const GROUP_NAMES = [
  "charging", "comfort", "security", "access", "alerts", "media", "software", "admin", "schedules",
] as const
export type GroupName = (typeof GROUP_NAMES)[number]

/** The E.4 groups the owner can switch, with the commands each one allows. */
export const GROUPS: Record<GroupName, { label: string; hint: string }> = {
  charging: { label: "Charging", hint: "Charge port, charging start and stop, charge limit and current" },
  comfort: {
    label: "Comfort",
    hint: "Climate, defrost, battery preconditioning, seats, steering wheel, Keep, Dog and Camp modes, Bioweapon Defense, Cabin Overheat Protection, closing the windows and sunroof",
  },
  security: { label: "Security", hint: "Lock, auto-secure, Sentry Mode on and off, Guest Mode, PIN to Drive" },
  access: { label: "Access", hint: "Unlock, frunk, trunk, doors, tonneau, windows vent, sunroof, HomeLink and remote start" },
  alerts: { label: "Alerts", hint: "Honk and flash" },
  media: { label: "Media", hint: "Media controls and volume" },
  software: { label: "Software", hint: "Software updates" },
  admin: { label: "Admin", hint: "Keep accessory power, low power mode, speed limit, Valet Mode, the car's name and removing keys" },
  schedules: {
    label: "Schedules",
    hint: "Schedule edits and the battery warm-up from Sentry Mate; also shares the schedules with Sentry Mate",
  },
}

export type ConnectionState = "off" | "connecting" | "connected" | "error"

export interface PairedView {
  car: string
  vin_h: string
  sm_kid: string
  sm_fingerprint: string
  pi_key: string
  pi_kid: string
  pi_fingerprint: string
  /** false while control is held off: the BLE car key is for another car, or there is none (answer Q43). */
  vin_matches: boolean
  /** The Pi has a BLE car key (a VIN) at all. */
  ble_key: boolean
}

export interface View {
  state: "ok" | "failed"
  error: string | null
  paired: PairedView | null
  link: { broker_url: string; user: string; spki_pin: string | null } | null
  connection: {
    state: ConnectionState
    detail: string | null
    since_ms: number | null
    retry_in_ms: number | null
    last_status_ms: number | null
    last_req_ms: number | null
    last_ping_ms: number | null
    outbox: number
    outbox_dropped: number
  }
  clock_synced: boolean
  control_on: boolean
  groups: { name: GroupName; on: boolean }[]
  limits: Limits
  car_codes: { required: boolean; slots: { id: string; label: string; locked_until_ms: number | null }[]; max: number }
  verbs: string[]
  drops: { count: number; reasons: Record<string, number> }
  log: { head_n: number }
  vin_configured: boolean
  /** I.6 auto-relock window, 30 to 300 seconds. */
  relock_s: number
  /** A remote sentry-off holds Sentry Mode off (keep-awake respects it). */
  sentry_hold: { since_ms: number | null } | null
  /** I.6 relock watches running now; master off and unpair drop them. */
  relock_watches: number
  /** The revision of the switches, limits and relock seconds; a change of them names the one it was made on. Null: an older Pi. */
  settings_rev: string | null
  /** Only in the answer to such a change: the revision it was made on top of. */
  settings_rev_was: string | null
  /** The car command running now. */
  busy: { id: string; verb: string } | null
}

/** The owner's limits on Sentry Mate's commands (I.4); null is "No limit". */
export interface Limits {
  opening_per_h: number | null
  risky_per_h: number | null
  all_per_min: number | null
}
export type LimitName = keyof Limits

/** The ranges the Pi takes. */
export const LIMITS: Record<LimitName, { min: number; max: number }> = {
  opening_per_h: { min: 0, max: 100 },
  risky_per_h: { min: 0, max: 100 },
  all_per_min: { min: 1, max: 100 },
}

/** Typed text as a limit, or null when it is not a whole number in range. */
export function limitNumber(name: LimitName, text: string): number | null {
  const value = Number(text)
  return /^\d{1,3}$/.test(text) && value >= LIMITS[name].min && value <= LIMITS[name].max ? value : null
}

export const RELOCK_MIN_S = 30
export const RELOCK_MAX_S = 300

export interface KeyPreview {
  fingerprint: string
  kid: string
  vin_h: string | null
}

export interface EnrolStart {
  token: string
  slot: string
  uri: string
  secret: string
  qr_svg: string
}

export interface LogEntryView {
  n: number
  at_ms: number
  kind: string
  line: string
}

export interface LogPage {
  head_n: number
  entries: LogEntryView[]
  more: boolean
}

export interface LogVerify {
  ok: boolean
  entries: number
  error: string | null
}

/** An answer the routes refused, with the route's own words. */
export class CarlinkError extends Error {
  status: number
  code: string
  constructor(status: number, code: string, message: string) {
    super(message)
    this.status = status
    this.code = code
  }
}

/** A call without any answer: the Pi may have got it, or may still get it. */
export class NoAnswer extends Error {}

const BAD = "Sentry Mate control sent an answer this page does not understand."

function fail(): never {
  throw new Error(BAD)
}

function obj(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : fail()
}

function str(value: unknown): string {
  return typeof value === "string" ? value : fail()
}

function strOrNull(value: unknown): string | null {
  return value === null || value === undefined ? null : str(value)
}

function num(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : fail()
}

function numOrNull(value: unknown): number | null {
  return value === null || value === undefined ? null : num(value)
}

function bool(value: unknown): boolean {
  return typeof value === "boolean" ? value : fail()
}

function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : fail()
}

const CONNECTION_STATES: readonly string[] = ["off", "connecting", "connected", "error"]

export function parseView(value: unknown): View {
  const v = obj(value)
  const state = str(v.state)
  if (state !== "ok" && state !== "failed") fail()
  const paired = v.paired === null || v.paired === undefined ? null : (() => {
    const p = obj(v.paired)
    return {
      car: str(p.car), vin_h: str(p.vin_h), sm_kid: str(p.sm_kid), sm_fingerprint: str(p.sm_fingerprint),
      pi_key: str(p.pi_key), pi_kid: str(p.pi_kid), pi_fingerprint: str(p.pi_fingerprint),
      vin_matches: bool(p.vin_matches), ble_key: bool(p.ble_key),
    }
  })()
  const link = v.link === null || v.link === undefined ? null : (() => {
    const l = obj(v.link)
    return { broker_url: str(l.broker_url), user: str(l.user), spki_pin: strOrNull(l.spki_pin) }
  })()
  const c = obj(v.connection)
  const connState = str(c.state)
  if (!CONNECTION_STATES.includes(connState)) fail()
  const groups = list(v.groups).map((item) => {
    const g = obj(item)
    const name = str(g.name)
    if (!(GROUP_NAMES as readonly string[]).includes(name)) fail()
    return { name: name as GroupName, on: bool(g.on) }
  })
  const l = obj(v.limits)
  const limit = (name: LimitName): number | null => {
    if (l[name] === null) return null
    return limitNumber(name, String(num(l[name]))) ?? fail()
  }
  const limits = { opening_per_h: limit("opening_per_h"), risky_per_h: limit("risky_per_h"), all_per_min: limit("all_per_min") }
  const relock = num(v.relock_s)
  if (!Number.isInteger(relock) || relock < RELOCK_MIN_S || relock > RELOCK_MAX_S) fail()
  const hold = v.sentry_hold === null || v.sentry_hold === undefined ? null : { since_ms: numOrNull(obj(v.sentry_hold).since_ms) }
  const busy = v.busy === null || v.busy === undefined ? null : (() => {
    const b = obj(v.busy)
    return { id: str(b.id), verb: str(b.verb) }
  })()
  const cc = obj(v.car_codes)
  const drops = obj(v.drops)
  const reasons: Record<string, number> = {}
  for (const [key, count] of Object.entries(obj(drops.reasons))) reasons[key] = num(count)
  return {
    state,
    error: strOrNull(v.error),
    paired,
    link,
    connection: {
      state: connState as ConnectionState,
      detail: strOrNull(c.detail),
      since_ms: numOrNull(c.since_ms),
      retry_in_ms: numOrNull(c.retry_in_ms),
      last_status_ms: numOrNull(c.last_status_ms),
      last_req_ms: numOrNull(c.last_req_ms),
      last_ping_ms: numOrNull(c.last_ping_ms),
      outbox: num(c.outbox),
      outbox_dropped: num(c.outbox_dropped),
    },
    clock_synced: bool(v.clock_synced),
    control_on: bool(v.control_on),
    groups,
    limits,
    car_codes: {
      required: bool(cc.required),
      slots: list(cc.slots).map((item) => {
        const s = obj(item)
        return { id: str(s.id), label: str(s.label), locked_until_ms: numOrNull(s.locked_until_ms) }
      }),
      max: num(cc.max),
    },
    verbs: list(v.verbs).map(str),
    drops: { count: num(drops.count), reasons },
    log: { head_n: num(obj(v.log).head_n) },
    vin_configured: bool(v.vin_configured),
    relock_s: relock,
    sentry_hold: hold,
    busy,
    relock_watches: v.relock_watches === undefined ? 0 : num(v.relock_watches),
    settings_rev: strOrNull(v.settings_rev),
    settings_rev_was: strOrNull(v.settings_rev_was),
  }
}

export function parsePreview(value: unknown): KeyPreview {
  const v = obj(value)
  return { fingerprint: str(v.fingerprint), kid: str(v.kid), vin_h: strOrNull(v.vin_h) }
}

export function parseEnrol(value: unknown): EnrolStart {
  const v = obj(value)
  return { token: str(v.token), slot: str(v.slot), uri: str(v.uri), secret: str(v.secret), qr_svg: str(v.qr_svg) }
}

export function parseLogPage(value: unknown): LogPage {
  const v = obj(value)
  return {
    head_n: num(v.head_n),
    entries: list(v.entries).map((item) => {
      const e = obj(item)
      return { n: num(e.n), at_ms: num(e.at_ms), kind: str(e.kind), line: str(e.line) }
    }),
    more: bool(v.more),
  }
}

export function parseLogVerify(value: unknown): LogVerify {
  const v = obj(value)
  return { ok: bool(v.ok), entries: num(v.entries), error: strOrNull(v.error) }
}

/** How long a call may go without an answer. */
const ANSWER_MS = 15_000

/**
 * One call to a carlink route. A change sends JSON (the routes refuse
 * anything else); a refusal becomes a `CarlinkError` with the route's words.
 * A lost connection must not hold back the changes that wait behind this one,
 * so every call has a time limit, but for the log's (a long log takes its time).
 */
export async function carlink<T>(
  method: "GET" | "POST" | "PUT" | "DELETE", path: string, parse: (value: unknown) => T, body?: unknown,
): Promise<T> {
  const init: RequestInit = { method, cache: "no-store" }
  if (method !== "GET") {
    init.headers = { "Content-Type": "application/json" }
    init.body = JSON.stringify(body ?? {})
  }
  const limit = path.startsWith("/log") ? null : AbortSignal.timeout(ANSWER_MS)
  init.signal = limit
  const failed = (err: unknown): never => {
    if (limit?.aborted) throw new NoAnswer("The Pi did not answer in time. Check what this page shows, then try again.")
    throw new NoAnswer(err instanceof Error ? err.message : String(err))
  }
  const response = await fetch(`/api/carlink${path}`, init).catch(failed)
  const data: unknown = await response.json().catch((err: unknown) => limit?.aborted ? failed(err) : null)
  if (!response.ok) {
    const answer = data && typeof data === "object" ? data as Record<string, unknown> : {}
    const message = typeof answer.error === "string" && answer.error ? answer.error : "Sentry Mate control did not answer. Try again."
    throw new CarlinkError(response.status, typeof answer.code === "string" ? answer.code : "", message)
  }
  return parse(data)
}

/** A fingerprint as 8 groups of 4 (B.1), whatever spacing it came with. */
export function groupFingerprint(text: string): string {
  const bare = text.replace(/[^A-Za-z0-9]/g, "").toUpperCase()
  return bare.match(/.{1,4}/g)?.join("-") ?? ""
}

/** The car slug inside a carlink login name `carlink-<car>-<8 hex>` (SPEC-Q44), if it is one. */
export function carFromUser(user: string): string | null {
  return /^carlink-(c[1-9][0-9]{0,9})-[0-9a-f]{8}$/.exec(user.trim())?.[1] ?? null
}

/** A Pi time (epoch ms) to the minute, in the browser's own format. */
export function piTime(ms: number | null): string | null {
  if (ms === null || !ms) return null
  return new Date(ms).toLocaleString(undefined, { year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" })
}

/** How long ago, in words. */
export function ago(ms: number | null, now: number): string | null {
  if (ms === null || !ms) return null
  const seconds = Math.max(0, Math.round((now - ms) / 1000))
  if (seconds < 60) return `${seconds} s ago`
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `${minutes} min ago`
  const hours = Math.floor(minutes / 60)
  if (hours < 48) return `${hours} h ago`
  return `${Math.floor(hours / 24)} d ago`
}

/** Copies text, with the fallback the Pi's plain-HTTP page needs. */
export async function copyText(text: string): Promise<boolean> {
  if (navigator.clipboard && window.isSecureContext) {
    try {
      await navigator.clipboard.writeText(text)
      return true
    } catch {
      // fall through
    }
  }
  const area = document.createElement("textarea")
  area.value = text
  area.setAttribute("readonly", "")
  area.style.position = "fixed"
  area.style.opacity = "0"
  document.body.appendChild(area)
  area.select()
  let ok: boolean
  try {
    ok = document.execCommand("copy")
  } catch {
    ok = false
  }
  document.body.removeChild(area)
  return ok
}

/** An SVG as a data URL for an `<img>` (never inner HTML). */
export function svgDataUrl(svg: string): string {
  return `data:image/svg+xml;base64,${btoa(svg)}`
}

/** Why control is held off by the car key (I.1, answer Q43), or null. Same words as the Pi's refusal msg. */
export function vinOffText(p: Pick<PairedView, "vin_matches" | "ble_key">): string | null {
  if (p.vin_matches) return null
  return p.ble_key ? "The Pi's car key is for a different car; pair again" : "The Pi has no BLE car key; set one up for this car"
}
