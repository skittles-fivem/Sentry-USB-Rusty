import { useCallback, useEffect, useRef, useState } from "react"
import { clockOrDay } from "@/lib/when"
import { parseSizeGiB } from "@/lib/setup/sizes"

// The removable USB car drive (GET /api/storage/drives): the car records on a
// USB drive, and on the SD card while that drive is away.

export type StoreName = "sd" | "usb"

export interface DriveStore {
  store: StoreName
  active: boolean
  mounted: boolean
  cam_bytes: number | null
  ready: boolean
}

/** What the Pi's drive watcher last wrote down. */
export interface WatchState {
  state: "usb_active" | "away" | "returning" | "held" | "needs_attention"
  reason: string
  /** Unix seconds this state began. */
  since: number
  dropouts_1h: number
  dropouts_24h: number
  temp_c: number | null
  switching: boolean
  switch_back_in_s: number | null
  /** "Switch to SD now" was used: no automatic return until it is replugged. */
  parked: boolean
  present: boolean
  mounted: boolean
  safe_to_unplug: boolean
}

export interface DriveEvent {
  time: number
  event: string
  reason?: string
  ssd_temp_c?: number
  car_gap_ms?: number
}

export interface UsbDisk {
  path: string
  id: string
  model: string
  serial: string
  size_bytes: number
  parts: { path: string; size_bytes: number; fstype: string; label: string }[]
  /** Why this drive can't be used, if it can't. */
  refusal: string | null
  suggested_gb: number
  is_car_drive: boolean
}

export interface Drives {
  removable_mode: boolean
  prepared: boolean
  unsupported: string | null
  active: StoreName
  usb_cam_size: string
  stores: DriveStore[]
  state: WatchState | null
  prepare: {
    running: boolean; step: string; error: string | null; done: boolean
    /** Seconds since it started, and the Unix time it ended (newer Pis). */
    elapsed_s?: number
    finished?: number
    /** With an error: the drive is ready, only turning it on failed. */
    drive_ready?: boolean
  } | null
  /** Files on the away USB drive, archived once it is back. */
  waiting_files?: number
  events?: DriveEvent[]
  disks?: UsbDisk[]
  disks_error?: string
}

/** The answer, when it is one (an older Pi or a proxy may send anything). */
export function drivesOf(data: unknown): Drives | null {
  const d = data as Partial<Drives> | null
  return d && typeof d.removable_mode === "boolean" && Array.isArray(d.stores) ? (d as Drives) : null
}

/**
 * The mode is on, or it was turned off and the Pi still has the drive: the
 * car first has to move to the SD card, and then the drive is let go.
 */
export function driveInUse(d: Drives | null): boolean {
  return !!d && (d.removable_mode || d.active === "usb" || d.state?.safe_to_unplug === false)
}

const CHANGED = "usb-drive-changed"

/** Something about the USB drive was changed here: look again at once. */
export function usbDriveChanged() {
  window.dispatchEvent(new Event(CHANGED))
}

/**
 * The drives, kept current while the drive is in use or being prepared.
 * Without either, asked once: nothing changes by itself then.
 */
export function useDrives({ query = "", everyMs = 10_000 }: { query?: string; everyMs?: number } = {}) {
  const [drives, setDrives] = useState<Drives | null>(null)
  const request = useRef<AbortController | null>(null)
  const load = useCallback(() => {
    request.current?.abort()
    const controller = new AbortController()
    request.current = controller
    return fetch(`/api/storage/drives${query}`, { signal: controller.signal })
      .then((response) => (response.ok ? response.json() : null))
      .then((data) => {
        const next = drivesOf(data)
        if (!controller.signal.aborted && next) setDrives(next)
      })
      .catch(() => {})
  }, [query])
  const busy = drives?.prepare?.running || drives?.state?.switching
  const live = driveInUse(drives) || drives?.prepare?.running
  useEffect(() => {
    void load()
    const again = () => void load()
    window.addEventListener(CHANGED, again)
    return () => {
      request.current?.abort()
      window.removeEventListener(CHANGED, again)
    }
  }, [load])
  useEffect(() => {
    if (!live) return
    const timer = setInterval(() => { if (!document.hidden) void load() }, busy ? 2000 : everyMs)
    return () => clearInterval(timer)
  }, [live, busy, everyMs, load])
  return { drives, reload: load }
}


export function waitText(seconds: number): string {
  return seconds < 90 ? `${Math.max(1, Math.round(seconds))} s` : `${Math.round(seconds / 60)} min`
}

export interface DriveNotice {
  tone: "amber" | "red" | "blue"
  title: string
  text: string
}

/** The line at the top of every page, or null when all is as it should be. */
export function driveNotice(drives: Drives | null): DriveNotice | null {
  const s = drives?.state
  if (!drives || !s || !driveInUse(drives)) return null
  if (!drives.removable_mode) {
    return drives.active === "usb"
      ? { tone: "blue", title: "Moving the car to the SD card", text: "Wait before you unplug the USB drive." }
      : { tone: "blue", title: "Letting go of the USB drive", text: "Wait before you unplug it." }
  }
  const reason = s.reason ? `${s.reason[0].toUpperCase()}${s.reason.slice(1)}. ` : ""
  switch (s.state) {
    case "away":
      if (s.parked) {
        return s.present && !s.safe_to_unplug
          ? { tone: "blue", title: "Letting go of the USB drive", text: "Wait before you unplug it." }
          : { tone: "blue", title: "Recording to the SD card", text: s.present ? "The USB drive is safe to unplug." : "The USB drive is unplugged." }
      }
      return {
        tone: "amber",
        title: `USB drive away since ${clockOrDay(s.since * 1000)}`,
        text: `${reason}The car records to the SD card until it is back.`,
      }
    case "returning":
      return {
        tone: "blue",
        title: "USB drive is back",
        text: s.switch_back_in_s
          ? `The car switches to it in about ${waitText(s.switch_back_in_s)}.`
          : "The car switches to it at the next quiet moment.",
      }
    case "held":
      return {
        tone: "amber",
        title: "USB drive held: recording to the SD card",
        text: `It dropped out ${s.dropouts_1h > 1 ? `${s.dropouts_1h} times in 1 h` : `${s.dropouts_24h} times in 24 h`}${s.temp_c ? ` (${s.temp_c} °C)` : ""}. Check its cable, power and heat.`,
      }
    case "needs_attention":
      return { tone: "red", title: "USB drive needs attention", text: `${reason}The car records to the SD card. The drive was left as it is.` }
    default:
      return null
  }
}

/** What the Pi does to a new drive, in order; `starts` is how its own step text begins. */
export const PREPARE_STEPS = [
  { starts: "Checking the tools", label: "Check the tools" },
  { starts: "Erasing", label: "Erase the drive" },
  { starts: "Formatting the drive", label: "Format it" },
  { starts: "Making the car's drive", label: "Make the car's drive" },
  { starts: "Writing everything", label: "Write everything to it" },
  { starts: "Turning the drive on", label: "Turn it on" },
]

/** A drive was just set up and the car has not been on it yet. Needs the drive log. */
export function newDriveReady(drives: Drives | null): boolean {
  const p = drives?.prepare
  if (!drives || !p?.done || !p.finished || !drives.removable_mode || drives.active !== "sd") return false
  if (drives.state?.parked || ["away", "held", "needs_attention"].includes(drives.state?.state ?? "")) return false
  return !(drives.events ?? []).some((e) => e.time > (p.finished ?? 0) && ["returned", "lost", "held", "switch"].includes(e.event))
}

const EVENTS: Record<string, string> = {
  lost: "Dropped out",
  mounted: "Connected",
  returned: "Car back on USB",
  held: "Held on SD",
  needs_attention: "Needs attention",
  switch: "Car switched",
  away: "Not connected",
  retry: "Trying again later",
  other_drive: "Another USB drive",
}
export const eventName = (event: string) => EVENTS[event] ?? event

/** The wizard's rule for the size box: a whole number of GB that fits. */
export function camSizeProblem(gb: string, disk: UsbDisk): string | null {
  const size = parseSizeGiB(`${gb}G`)
  if (!size || size < 30) return "At least 30 GB."
  // The Pi checks the exact room again before it erases anything.
  if (size * 2 ** 30 > disk.size_bytes) return "Larger than the drive."
  return null
}

/** POST one of the drive actions; the Pi's own words when it refuses. */
export async function usbAction(action: string, body?: unknown): Promise<void> {
  const response = await fetch(`/api/storage/usb/${action}`, {
    method: "POST",
    ...(body === undefined ? {} : { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }),
  })
  if (!response.ok) {
    const data = await response.json().catch(() => null)
    throw new Error(typeof data?.error === "string" ? data.error : "The Pi could not do that. Try again.")
  }
  usbDriveChanged()
}
